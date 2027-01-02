//! Spec 01, The web bridge: the page's golden fixtures, written from `tender-api`'s own types
//! so the page's decoders are tested against what the daemon serializes. A variant added to one
//! of those types fails to compile here until it has a fixture.

use std::fs;
use std::path::{Path, PathBuf};

use http::StatusCode;
use serde::Serialize;
use serde_json::{Value, json};
use tender_api::{
    ActivityCheckpoint, ActivityCloseState, ActivityClosingType, ActivityEntry, ActivityKind,
    ActivityPage, ActivityPageItem, ActivitySpliceState, ActivityStatus, ActivityTxState, Address,
    Balance, Changed, Channel, ChannelState, Channels, CloseChannelResponse, CloseFundingNeeded,
    CloseMode, ClosingHold, Commitments, EVENT_CHANNEL_CLOSED, EVENT_INVOICE_EXPIRED,
    EVENT_INVOICE_PAID, EVENT_INVOICE_PAYMENT_FAILED, EVENT_LAGGED, EVENT_NAMES,
    EVENT_ONCHAIN_PAYMENT_BUMP_FAILED, EVENT_ONCHAIN_PAYMENT_CONFIRMED,
    EVENT_ONCHAIN_PAYMENT_CONFIRMING, EVENT_ONCHAIN_PAYMENT_CONFLICTED,
    EVENT_ONCHAIN_PAYMENT_FAILED, EVENT_ONCHAIN_RECEIVED, EVENT_PAYMENT_FAILED,
    EVENT_PAYMENT_SUCCEEDED, EVENT_SPLICE_IN_CONFIRMED, EVENT_SPLICE_IN_FAILED,
    EVENT_SPLICE_IN_HELD, EVENT_SPLICE_IN_STARTED, Failure, Fee, FeePriority, HeldPart, Invoice,
    InvoiceState, Lagged, LeftOutCoins, LnurlInvoice, MsatString, Node, OnchainPayment,
    OnchainPaymentPreflight, OnchainPaymentSource, OnchainPaymentState,
    OnchainPaymentTierPreflight, OnchainTierOutcome, OnchainTierQuote, OnchainTierSource, Payment,
    PaymentPreflight, PaymentState, PendingPart, PreflightAttempt, PreflightFit, ProblemDetails,
    RoutingFeeEstimate, SignedMsatString,
};
use tender_core::activity::SignedMsat;
use tender_core::amount::Msat;

use crate::admit::Config;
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

fn closing_pending_parts() -> [PendingPart; 5] {
    [
        PendingPart::Closing {
            amount_msat: msat(3_000),
            channel_id: hash("cc"),
            unlock_height: Some(144),
            held: None,
        },
        PendingPart::Closing {
            amount_msat: msat(4_000),
            channel_id: hash("dd"),
            unlock_height: None,
            held: None,
        },
        PendingPart::Closing {
            amount_msat: msat(40_000_000),
            channel_id: hash("d1"),
            unlock_height: None,
            held: Some(ClosingHold::FeeOverLimit {
                estimate_sat_per_vb: 50,
                limit_sat_per_vb: 25,
            }),
        },
        PendingPart::Closing {
            amount_msat: msat(4_000_000),
            channel_id: hash("d2"),
            unlock_height: None,
            held: Some(ClosingHold::FeeOverShare {
                fee_msat: msat(3_019_000),
                max_share_percent: 30,
            }),
        },
        PendingPart::Closing {
            amount_msat: msat(400_000),
            channel_id: hash("d3"),
            unlock_height: None,
            held: Some(ClosingHold::Uneconomic {
                fee_msat: msat(111_000),
            }),
        },
    ]
}

fn pending_parts() -> Vec<PendingPart> {
    let mut parts = vec![
        PendingPart::BelowDust {
            amount_msat: msat(1_000),
            added_msat: msat(2_000),
            limit_msat: msat(330_000),
        },
        PendingPart::BelowFee {
            amount_msat: msat(5_000),
            fee_rate_sat_per_vb: 2,
        },
    ];
    parts.extend(closing_pending_parts());
    parts.extend([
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
    ]);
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
    let closing_holds: Vec<ClosingHold> = parts
        .iter()
        .filter_map(|part| match *part {
            PendingPart::Closing {
                held: Some(hold), ..
            } => Some(hold),
            _ => None,
        })
        .collect();
    covers(
        &closing_holds,
        |hold| match hold {
            ClosingHold::FeeOverLimit { .. } => 0,
            ClosingHold::FeeOverShare { .. } => 1,
            ClosingHold::Uneconomic { .. } => 2,
        },
        3,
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
            close_needs_coins: Some(CloseFundingNeeded {
                min_msat: msat(546_000),
                recommended_msat: msat(1_200_000),
                unconfirmed_msat: msat(0),
            }),
        },
        Balance {
            spendable_msat: msat(0),
            pending_msat: msat(0),
            pending: Vec::new(),
            uncounted: false,
            synced_at: None,
            lightning_synced_at: Some("2026-12-22T10:00:05Z".to_string()),
            onchain_synced_at: None,
            close_needs_coins: None,
        },
        Balance {
            spendable_msat: msat(0),
            pending_msat: msat(0),
            pending: Vec::new(),
            uncounted: false,
            synced_at: Some("2026-12-22T10:00:00Z".to_string()),
            lightning_synced_at: Some("2026-12-22T10:00:00Z".to_string()),
            onchain_synced_at: Some("2026-12-22T10:00:00Z".to_string()),
            close_needs_coins: Some(CloseFundingNeeded {
                min_msat: msat(546_000),
                recommended_msat: msat(1_200_000),
                unconfirmed_msat: msat(1_000_000),
            }),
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

fn channel(
    id: &str,
    state: ChannelState,
    commitments: Option<Commitments>,
    funded: bool,
) -> Channel {
    Channel {
        channel_id: hash(id),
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
        channel(
            "c0",
            ChannelState::Closing,
            Some(Commitments::Anchors),
            true,
        ),
        channel("c1", ChannelState::Offline, Some(Commitments::Other), true),
        channel("c2", ChannelState::Opening, None, false),
        channel("c3", ChannelState::Usable, Some(Commitments::ZeroFee), true),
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

fn close_responses() -> Vec<CloseChannelResponse> {
    let modes = [CloseMode::Cooperative, CloseMode::Force];
    covers(
        &modes,
        |mode| match mode {
            CloseMode::Cooperative => 0,
            CloseMode::Force => 1,
        },
        2,
    );
    modes
        .into_iter()
        .map(|requested_mode| CloseChannelResponse {
            channel_id: hash("c3"),
            counterparty: format!("02{}", hash("dd")),
            requested_mode,
        })
        .collect()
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

fn preflights() -> Vec<PaymentPreflight> {
    let fits = PaymentPreflight {
        payment_hash: hash("22"),
        description: "coffee".to_string(),
        expires_at: Some("2026-12-28T12:00:00Z".to_string()),
        attempt: PreflightAttempt::First,
        amount_msat: Some(msat(50_000)),
        limit_msat: Some(msat(1_000_000)),
        fit: Some(PreflightFit::Fits),
        max_fee_msat: Some(msat(50_500)),
    };
    let preflights = vec![
        fits.clone(),
        PaymentPreflight {
            attempt: PreflightAttempt::Again,
            limit_msat: Some(msat(60_000)),
            fit: Some(PreflightFit::OverWithFee),
            ..fits.clone()
        },
        PaymentPreflight {
            description: String::new(),
            expires_at: None,
            amount_msat: None,
            fit: None,
            max_fee_msat: None,
            ..fits.clone()
        },
        PaymentPreflight {
            limit_msat: None,
            fit: None,
            ..fits
        },
    ];
    covers(
        &preflights,
        |preflight| match preflight.attempt {
            PreflightAttempt::Again => 0,
            PreflightAttempt::First => 1,
        },
        2,
    );
    covers(
        &preflights,
        |preflight| match preflight.fit {
            None => 0,
            Some(PreflightFit::Fits) => 1,
            Some(PreflightFit::OverWithFee) => 2,
        },
        3,
    );
    preflights
}

fn estimates() -> Vec<RoutingFeeEstimate> {
    let max_fee_msat = msat(50_500);
    let estimates = vec![
        RoutingFeeEstimate::Estimated {
            fee_msat: msat(0),
            max_fee_msat,
        },
        RoutingFeeEstimate::Estimated {
            fee_msat: msat(1_000),
            max_fee_msat,
        },
        RoutingFeeEstimate::NoSnapshot { max_fee_msat },
        RoutingFeeEstimate::NoUsableChannel { max_fee_msat },
        RoutingFeeEstimate::RouteNotFound {
            limit_msat: Some(msat(60_000)),
            max_fee_msat,
        },
        RoutingFeeEstimate::RouteNotFound {
            limit_msat: None,
            max_fee_msat,
        },
    ];
    covers(
        &estimates,
        |estimate| match estimate {
            RoutingFeeEstimate::Estimated { .. } => 0,
            RoutingFeeEstimate::NoSnapshot { .. } => 1,
            RoutingFeeEstimate::NoUsableChannel { .. } => 2,
            RoutingFeeEstimate::RouteNotFound { .. } => 3,
        },
        4,
    );
    estimates
}

fn onchain_payment(state: OnchainPaymentState) -> OnchainPayment {
    let base = OnchainPayment {
        id: hash("33"),
        address: "bcrt1qfixtureaddress".to_string(),
        amount_msat: Some(msat(50_000_000)),
        fee_rate_sat_per_kvb: 12_000,
        estimate_sat_per_kvb: 10_000,
        state,
        txid: None,
        fee_msat: Fee::NotYet,
        confirmations: None,
        failure: None,
        bump_id: None,
    };
    let signed = |fee_msat, confirmations| OnchainPayment {
        txid: Some(hash("dd")),
        fee_msat,
        confirmations: Some(confirmations),
        ..base.clone()
    };
    match state {
        OnchainPaymentState::Confirmed => OnchainPayment {
            bump_id: Some("44".repeat(16)),
            ..signed(Fee::Known(msat(0)), 3)
        },
        OnchainPaymentState::Confirming => signed(Fee::Unknown, 0),
        OnchainPaymentState::Conflicted => signed(Fee::Known(msat(1_410_000)), 0),
        OnchainPaymentState::Failed => OnchainPayment {
            amount_msat: None,
            failure: Some(plain("peer_disconnected")),
            ..base
        },
        OnchainPaymentState::Negotiating => OnchainPayment {
            amount_msat: None,
            ..base
        },
    }
}

fn onchain_payments() -> Vec<OnchainPayment> {
    let payments: Vec<OnchainPayment> = [
        OnchainPaymentState::Negotiating,
        OnchainPaymentState::Confirming,
        OnchainPaymentState::Confirmed,
        OnchainPaymentState::Conflicted,
        OnchainPaymentState::Failed,
    ]
    .into_iter()
    .map(onchain_payment)
    .collect();
    covers(
        &payments,
        |payment| match payment.state {
            OnchainPaymentState::Confirmed => 0,
            OnchainPaymentState::Confirming => 1,
            OnchainPaymentState::Conflicted => 2,
            OnchainPaymentState::Failed => 3,
            OnchainPaymentState::Negotiating => 4,
        },
        5,
    );
    payments
}

fn onchain_preflights() -> Vec<OnchainPaymentPreflight> {
    let splice_out = OnchainPaymentPreflight {
        source: OnchainPaymentSource::SpliceOut,
        amount_msat: msat(50_000_000),
        fee_msat: msat(321_000),
        fee_rate_sat_per_kvb: 12_000,
        estimate_sat_per_kvb: 10_000,
        left_out: None,
    };
    let direct = OnchainPaymentPreflight {
        source: OnchainPaymentSource::Direct,
        ..splice_out.clone()
    };
    let preflights = vec![
        splice_out,
        direct.clone(),
        OnchainPaymentPreflight {
            left_out: Some(LeftOutCoins {
                locked_msat: msat(5_000_000),
                unconfirmed_msat: msat(0),
            }),
            ..direct
        },
    ];
    covers(
        &preflights,
        |preflight| match preflight.source {
            OnchainPaymentSource::Direct => 0,
            OnchainPaymentSource::SpliceOut => 1,
        },
        2,
    );
    preflights
}

/// Tiers at `rates`, over a 15 sat/vB limit where above it.
fn tier_preflight(source: OnchainTierSource, rates: [u64; 3]) -> OnchainPaymentTierPreflight {
    let limit_sat_per_kvb = 15_000;
    let tier = |priority, rate_sat_per_kvb: u64| {
        // A splice-out of one input and output is about 181 vB.
        let fee_sat = (rate_sat_per_kvb * 181).div_ceil(1_000);
        OnchainTierQuote {
            priority,
            rate_sat_per_kvb,
            over_limit: rate_sat_per_kvb > limit_sat_per_kvb,
            outcome: OnchainTierOutcome::Available {
                amount_msat: msat(50_000_000),
                fee_msat: msat(fee_sat * 1_000),
            },
        }
    };
    let [low, medium, high] = rates;
    OnchainPaymentTierPreflight {
        source,
        limit_sat_per_kvb,
        all_tiers_equal: low == high,
        at_minimum: high <= 100,
        tiers: [
            tier(FeePriority::Low, low),
            tier(FeePriority::Medium, medium),
            tier(FeePriority::High, high),
        ],
    }
}

/// In the order the page's tests name them: normal, at the minimum, flat, `high` over the
/// limit, `medium` over, every tier over, and a direct send with a tier refused.
fn onchain_tiers() -> Vec<OnchainPaymentTierPreflight> {
    let splice = |rates| tier_preflight(OnchainTierSource::SpliceOut, rates);
    let mut direct = tier_preflight(
        OnchainTierSource::Direct {
            left_out: Some(LeftOutCoins {
                locked_msat: msat(5_000_000),
                unconfirmed_msat: msat(0),
            }),
        },
        [500, 782, 3_000],
    );
    if let Some(high) = direct.tiers.last_mut() {
        high.outcome = OnchainTierOutcome::Refused {
            problem: ProblemDetails {
                kind: "/problems/amount-over-maximum".to_string(),
                title: "A title".to_string(),
                status: 422,
                detail: "A detail.".to_string(),
                causes: Vec::new(),
                fields: serde_json::Map::new(),
            },
        };
    }
    let tiers = vec![
        splice([500, 782, 3_000]),
        splice([100, 100, 100]),
        splice([2_000, 2_000, 2_000]),
        splice([2_000, 8_000, 20_000]),
        splice([2_000, 20_000, 30_000]),
        splice([16_000, 20_000, 30_000]),
        direct,
    ];
    covers(
        &tiers,
        |preflight| match preflight.source {
            OnchainTierSource::Direct { .. } => 0,
            OnchainTierSource::SpliceOut => 1,
        },
        2,
    );
    tiers
}

/// Sends below 1 sat/vB: one unconfirmed, and one the LSP aborted.
fn sub_one_payments() -> Vec<OnchainPayment> {
    let at_200 = |payment: OnchainPayment| OnchainPayment {
        fee_rate_sat_per_kvb: 200,
        estimate_sat_per_kvb: 500,
        ..payment
    };
    vec![
        at_200(onchain_payment(OnchainPaymentState::Confirming)),
        OnchainPayment {
            failure: Some(plain("counterparty_aborted")),
            ..at_200(onchain_payment(OnchainPaymentState::Failed))
        },
    ]
}

fn invalid_onchain_tiers() -> Vec<Value> {
    let normal = json!(onchain_tiers().first());
    let refused = |kind: &str, edit: fn(&mut Value)| {
        invalid(kind, "onchainTiers", with(normal.clone(), edit))
    };
    vec![
        refused("OnchainTiersOrder", |p| {
            p["tiers"][0]["priority"] = json!("high");
        }),
        refused("OnchainInvalidRate", |p| {
            p["tiers"][1]["rate_sat_per_kvb"] = json!(99);
        }),
        refused("OnchainInvalidRate", |p| {
            p["limit_sat_per_kvb"] = json!(0);
        }),
        refused("Malformed", |p| {
            p["tiers"][2]["outcome"]["kind"] = json!("maybe");
        }),
        refused("Malformed", |p| {
            p["tiers"] = json!([]);
        }),
        refused("Malformed", |p| {
            p["left_out"] = json!({ "locked_msat": "1", "unconfirmed_msat": "0" });
        }),
    ]
}

/// Problems with the numbers the page reads, under the fields the daemon writes them in.
fn problems() -> Vec<ProblemDetails> {
    [
        (
            "fee-rate-below-estimate",
            json!({ "fee_rate_sat_per_kvb": 1_000, "estimate_sat_per_kvb": 10_000 }),
        ),
        (
            "fee-rate-over-limit",
            json!({ "estimate_sat_per_kvb": 60_000, "limit_sat_per_kvb": 50_000 }),
        ),
        (
            "bump-fee-rate-too-low",
            json!({ "fee_rate_sat_per_kvb": 5_000, "min_fee_rate_sat_per_kvb": 11_000 }),
        ),
        (
            "amount-below-dust",
            json!({ "amount_msat": msat(1_000), "limit_msat": msat(294_000) }),
        ),
        (
            "amount-over-maximum",
            json!({ "max_msat": msat(80_000_000) }),
        ),
        (
            "splice-unlocked",
            json!({ "txid": hash("ee"), "confirmations": 2 }),
        ),
    ]
    .into_iter()
    .map(|(kind, fields)| ProblemDetails {
        kind: format!("/problems/{kind}"),
        title: "A title".to_string(),
        status: if kind == "splice-unlocked" { 409 } else { 422 },
        detail: "A detail.".to_string(),
        causes: Vec::new(),
        fields: fields.as_object().cloned().unwrap_or_default(),
    })
    .collect()
}

fn signed(amount: i128) -> SignedMsatString {
    SignedMsatString(SignedMsat(amount))
}

fn entry(
    id: &str,
    status: ActivityStatus,
    delta: Option<i128>,
    kind: ActivityKind,
) -> ActivityEntry {
    ActivityEntry {
        id: id.to_string(),
        created_at: "2026-12-22T10:00:00Z".to_string(),
        status,
        delta_msat: delta.map(signed),
        finalized: status != ActivityStatus::Pending,
        kind,
    }
}

fn anchor_bumps() -> Vec<ActivityEntry> {
    vec![
        entry(
            "ab_01",
            ActivityStatus::Pending,
            None,
            ActivityKind::AnchorBump {
                channel_id: None,
                confirmations: 0,
                fee_msat: None,
                state: ActivityTxState::Unconfirmed,
                txid: hash("a1"),
            },
        ),
        entry(
            "ab_02",
            ActivityStatus::Settled,
            Some(-500_000),
            ActivityKind::AnchorBump {
                channel_id: Some(hash("cc")),
                confirmations: 6,
                fee_msat: Some(msat(500_000)),
                state: ActivityTxState::Confirmed,
                txid: hash("a2"),
            },
        ),
    ]
}

fn channel_close(closing_type: ActivityClosingType, state: ActivityCloseState) -> ActivityKind {
    ActivityKind::ChannelClose {
        channel_id: hash("cc"),
        closing_type,
        channel_balance_msat: None,
        claimed_msat: signed(900_000),
        fee_msat: None,
        close_loss_msat: None,
        funding_txid: Some(hash("ee")),
        funding_vout: Some(1),
        state,
        unlock_height: None,
    }
}

fn channel_closes() -> Vec<ActivityEntry> {
    vec![
        entry(
            "cc_01",
            ActivityStatus::Settled,
            Some(-200_000),
            ActivityKind::ChannelClose {
                channel_id: hash("cc"),
                closing_type: ActivityClosingType::Cooperative,
                channel_balance_msat: Some(msat(1_100_000)),
                claimed_msat: signed(900_000),
                fee_msat: Some(msat(150_000)),
                close_loss_msat: Some(signed(50_000)),
                funding_txid: Some(hash("ee")),
                funding_vout: Some(1),
                state: ActivityCloseState::Settled,
                unlock_height: None,
            },
        ),
        entry(
            "cc_02",
            ActivityStatus::Pending,
            None,
            ActivityKind::ChannelClose {
                channel_id: hash("dd"),
                closing_type: ActivityClosingType::LocalForce,
                channel_balance_msat: None,
                claimed_msat: signed(0),
                fee_msat: None,
                close_loss_msat: None,
                funding_txid: None,
                funding_vout: None,
                state: ActivityCloseState::Closing,
                unlock_height: Some(344),
            },
        ),
        entry(
            "cc_03",
            ActivityStatus::Settled,
            Some(0),
            channel_close(ActivityClosingType::Other, ActivityCloseState::Settled),
        ),
        entry(
            "cc_04",
            ActivityStatus::Pending,
            None,
            channel_close(
                ActivityClosingType::RemoteForce,
                ActivityCloseState::Closing,
            ),
        ),
        entry(
            "cc_05",
            ActivityStatus::Settled,
            Some(-100_000),
            channel_close(ActivityClosingType::Revoked, ActivityCloseState::Settled),
        ),
    ]
}

fn ln_receives() -> Vec<ActivityEntry> {
    [("lr_01", 0, 1_000_000), ("lr_02", 10_000, 990_000)]
        .map(|(id, fee, amount)| {
            entry(
                id,
                ActivityStatus::Settled,
                Some(i128::from(amount)),
                ActivityKind::LnReceive {
                    amount_msat: msat(amount),
                    fee_msat: msat(fee),
                    payment_hash: hash("11"),
                },
            )
        })
        .into()
}

fn ln_send(
    id: &str,
    status: ActivityStatus,
    delta: i128,
    fee: Option<u64>,
    failure: Option<Failure>,
) -> ActivityEntry {
    entry(
        id,
        status,
        Some(delta),
        ActivityKind::LnSend {
            amount_msat: msat(50_000),
            failure,
            fee_msat: fee.map(msat),
            payment_hash: hash("22"),
        },
    )
}

fn ln_sends() -> Vec<ActivityEntry> {
    vec![
        ln_send("ls_01", ActivityStatus::Pending, -50_000, None, None),
        ln_send("ls_02", ActivityStatus::Settled, -50_012, Some(12), None),
        ln_send("ls_03", ActivityStatus::Settled, -50_000, Some(0), None),
        ln_send(
            "ls_04",
            ActivityStatus::Failed,
            0,
            None,
            Some(plain("route_not_found")),
        ),
    ]
}

fn onchain_deposits() -> Vec<ActivityEntry> {
    [
        (
            "od_01",
            ActivityStatus::Pending,
            0,
            ActivityTxState::Unconfirmed,
        ),
        (
            "od_02",
            ActivityStatus::Settled,
            6,
            ActivityTxState::Confirmed,
        ),
        (
            "od_03",
            ActivityStatus::Failed,
            0,
            ActivityTxState::Conflicted,
        ),
    ]
    .map(|(id, status, confirmations, state)| {
        entry(
            id,
            status,
            Some(if status == ActivityStatus::Failed {
                0
            } else {
                2_000_000
            }),
            ActivityKind::OnchainDeposit {
                amount_msat: msat(2_000_000),
                confirmations,
                state,
                txid: hash("bb"),
            },
        )
    })
    .into()
}

fn onchain_sends() -> Vec<ActivityEntry> {
    [
        (
            "os_01",
            ActivityStatus::Pending,
            OnchainPaymentState::Negotiating,
        ),
        (
            "os_02",
            ActivityStatus::Pending,
            OnchainPaymentState::Confirming,
        ),
        (
            "os_03",
            ActivityStatus::Settled,
            OnchainPaymentState::Confirmed,
        ),
        (
            "os_04",
            ActivityStatus::Failed,
            OnchainPaymentState::Conflicted,
        ),
        ("os_05", ActivityStatus::Failed, OnchainPaymentState::Failed),
    ]
    .map(|(id, status, state)| {
        let signed_tx = !matches!(
            state,
            OnchainPaymentState::Failed | OnchainPaymentState::Negotiating
        );
        let delta = match state {
            OnchainPaymentState::Confirmed | OnchainPaymentState::Confirming => Some(-1_100_000),
            OnchainPaymentState::Conflicted | OnchainPaymentState::Failed => Some(0),
            OnchainPaymentState::Negotiating => None,
        };
        entry(
            id,
            status,
            delta,
            ActivityKind::OnchainSend {
                onchain_payment_id: hash("33"),
                address: "bcrt1qfixtureaddress".to_string(),
                amount_msat: signed_tx.then(|| msat(2_000_000)),
                fee_msat: signed_tx.then(|| msat(100_000)),
                returned_msat: msat(if signed_tx { 1_000_000 } else { 0 }),
                confirmations: u32::from(state == OnchainPaymentState::Confirmed),
                state,
                txid: signed_tx.then(|| hash("dd")),
            },
        )
    })
    .into()
}

fn splice_ins() -> Vec<ActivityEntry> {
    [
        (
            "si_01",
            ActivityStatus::Pending,
            ActivitySpliceState::Unconfirmed,
        ),
        (
            "si_02",
            ActivityStatus::Settled,
            ActivitySpliceState::Confirmed,
        ),
        (
            "si_03",
            ActivityStatus::Failed,
            ActivitySpliceState::Conflicted,
        ),
        ("si_04", ActivityStatus::Failed, ActivitySpliceState::Failed),
    ]
    .map(|(id, status, state)| {
        entry(
            id,
            status,
            Some(if status == ActivityStatus::Failed {
                0
            } else {
                -300_000
            }),
            ActivityKind::SpliceIn {
                added_msat: msat(5_000_000),
                confirmations: u32::from(state == ActivitySpliceState::Confirmed),
                fee_msat: msat(300_000),
                state,
                txid: (state != ActivitySpliceState::Failed).then(|| hash("99")),
            },
        )
    })
    .into()
}

fn activity_entries() -> Vec<ActivityEntry> {
    let entries = [
        anchor_bumps(),
        channel_closes(),
        ln_receives(),
        ln_sends(),
        onchain_deposits(),
        onchain_sends(),
        splice_ins(),
        vec![entry(
            "un_01",
            ActivityStatus::Settled,
            Some(-1),
            ActivityKind::Unattributed {},
        )],
    ]
    .concat();
    covers(
        &entries,
        |entry| match entry.kind {
            ActivityKind::AnchorBump { .. } => 0,
            ActivityKind::ChannelClose { .. } => 1,
            ActivityKind::LnReceive { .. } => 2,
            ActivityKind::LnSend { .. } => 3,
            ActivityKind::OnchainDeposit { .. } => 4,
            ActivityKind::OnchainSend { .. } => 5,
            ActivityKind::SpliceIn { .. } => 6,
            ActivityKind::Unattributed {} => 7,
        },
        8,
    );
    covers(
        &entries,
        |entry| match entry.status {
            ActivityStatus::Failed => 0,
            ActivityStatus::Pending => 1,
            ActivityStatus::Settled => 2,
        },
        3,
    );
    activity_states_are_covered(&entries);
    entries
}

/// Asserts that `entries` reach every variant of each kind's own enums.
fn activity_states_are_covered(entries: &[ActivityEntry]) {
    let closes: Vec<_> = entries
        .iter()
        .filter_map(|entry| match entry.kind {
            ActivityKind::ChannelClose {
                closing_type,
                state,
                ..
            } => Some((closing_type, state)),
            _ => None,
        })
        .collect();
    covers(
        &closes,
        |(closing_type, _)| match closing_type {
            ActivityClosingType::Cooperative => 0,
            ActivityClosingType::LocalForce => 1,
            ActivityClosingType::Other => 2,
            ActivityClosingType::RemoteForce => 3,
            ActivityClosingType::Revoked => 4,
        },
        5,
    );
    covers(
        &closes,
        |(_, state)| match state {
            ActivityCloseState::Closing => 0,
            ActivityCloseState::Settled => 1,
        },
        2,
    );
    let deposits: Vec<_> = entries
        .iter()
        .filter_map(|entry| match entry.kind {
            ActivityKind::OnchainDeposit { state, .. } => Some(state),
            _ => None,
        })
        .collect();
    covers(
        &deposits,
        |state| match state {
            ActivityTxState::Confirmed => 0,
            ActivityTxState::Conflicted => 1,
            ActivityTxState::Unconfirmed => 2,
        },
        3,
    );
    let sends: Vec<_> = entries
        .iter()
        .filter_map(|entry| match entry.kind {
            ActivityKind::OnchainSend { state, .. } => Some(state),
            _ => None,
        })
        .collect();
    covers(
        &sends,
        |state| match state {
            OnchainPaymentState::Confirmed => 0,
            OnchainPaymentState::Confirming => 1,
            OnchainPaymentState::Conflicted => 2,
            OnchainPaymentState::Failed => 3,
            OnchainPaymentState::Negotiating => 4,
        },
        5,
    );
    let splices: Vec<_> = entries
        .iter()
        .filter_map(|entry| match entry.kind {
            ActivityKind::SpliceIn { state, .. } => Some(state),
            _ => None,
        })
        .collect();
    covers(
        &splices,
        |state| match state {
            ActivitySpliceState::Confirmed => 0,
            ActivitySpliceState::Conflicted => 1,
            ActivitySpliceState::Failed => 2,
            ActivitySpliceState::Unconfirmed => 3,
        },
        4,
    );
}

fn activity_problem(id: Option<&str>) -> ActivityPageItem {
    ActivityPageItem::Problem {
        id: id.map(str::to_string),
        problem: Box::new(ProblemDetails {
            kind: "/problems/activity-unreadable".to_string(),
            title: "The activity feed cannot be read".to_string(),
            status: 500,
            detail: "Check the store.".to_string(),
            causes: vec!["corrupt".to_string()],
            fields: serde_json::Map::new(),
        }),
    }
}

/// A first page, then the last, which alone has the checkpoint.
fn activity() -> Vec<ActivityPage> {
    let mut items: Vec<ActivityPageItem> = activity_entries()
        .into_iter()
        .map(|entry| ActivityPageItem::Entry(Box::new(entry)))
        .collect();
    items.push(activity_problem(Some("lr_00")));
    let last = vec![activity_problem(None)];
    let all: Vec<&ActivityPageItem> = items.iter().chain(&last).collect();
    covers(
        &all,
        |item| match item {
            ActivityPageItem::Entry(_) => 0,
            ActivityPageItem::Problem { id: Some(_), .. } => 1,
            ActivityPageItem::Problem { id: None, .. } => 2,
        },
        3,
    );
    vec![
        ActivityPage {
            entries: items,
            checkpoint: None,
            next: Some("activity.3132".to_string()),
        },
        ActivityPage {
            entries: last,
            checkpoint: Some(ActivityCheckpoint {
                opening_balance_msat: Some(signed(0)),
                checkpoint_balance_msat: signed(-7),
                checkpoint_count: 50,
                updated_at: "2026-12-22T10:00:00Z".to_string(),
            }),
            next: None,
        },
    ]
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
        bump_id: None,
        channel_id: None,
        closing_type: None,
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
        EVENT_CHANNEL_CLOSED => json!(Changed {
            channel_id: Some(hash("cc")),
            closing_type: Some(ActivityClosingType::LocalForce),
            ..changed("/channels".to_string())
        }),
        EVENT_INVOICE_EXPIRED | EVENT_INVOICE_PAID => json!(changed(invoice)),
        EVENT_INVOICE_PAYMENT_FAILED => json!(with_failure(invoice, overcharged())),
        EVENT_LAGGED => json!(Lagged { missed: 3 }),
        EVENT_ONCHAIN_PAYMENT_BUMP_FAILED => {
            json!(Changed {
                bump_id: Some("44".repeat(16)),
                ..with_failure(onchain_payment, plain("fee_rate_too_low"))
            })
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
        edited("LockedClosingWithHold", &|b| {
            b["pending"][closing]["held"] = json!({
                "reason": "uneconomic",
                "fee_msat": "111000"
            });
        }),
        edited("FeeEstimateNotOverLimit", &|b| {
            b["pending"][closing]["unlock_height"] = Value::Null;
            b["pending"][closing]["held"] = json!({
                "reason": "fee_over_limit",
                "estimate_sat_per_vb": 25,
                "limit_sat_per_vb": 25
            });
        }),
        edited("Malformed", &|b| b["spendable_msat"] = json!(" 12")),
        edited("Malformed", &|b| {
            b["spendable_msat"] = json!("18446744073709551616");
        }),
        edited("Malformed", &|b| {
            b["pending"][0]["reason"] = json!("refunded");
        }),
        edited("PendingSumMismatch", &|b| b["pending_msat"] = json!("1")),
        edited("CloseFundingNotWholeSats", &|b| {
            b["close_needs_coins"]["min_msat"] = json!("546001");
        }),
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

fn invalid_onchain_payments() -> Vec<Value> {
    let of = |state| json!(onchain_payment(state));
    let negotiating = of(OnchainPaymentState::Negotiating);
    let confirming = of(OnchainPaymentState::Confirming);
    let confirmed = of(OnchainPaymentState::Confirmed);
    let conflicted = of(OnchainPaymentState::Conflicted);
    let failed = of(OnchainPaymentState::Failed);
    let refused = |kind: &str, value: Value| invalid(kind, "onchainPayment", value);
    let set = |kind: &str, base: &Value, field: &str, value: Value| {
        refused(kind, with(base.clone(), |p| p[field] = value))
    };
    let removed =
        |kind: &str, base: &Value, field: &str| refused(kind, without(base.clone(), field));
    vec![
        set(
            "OnchainConfirmationsNonZero",
            &confirming,
            "confirmations",
            json!(1),
        ),
        set(
            "OnchainConfirmationsNonZero",
            &conflicted,
            "confirmations",
            json!(1),
        ),
        set(
            "OnchainConfirmedZeroConfirmations",
            &confirmed,
            "confirmations",
            json!(0),
        ),
        set("OnchainEmptyAddress", &negotiating, "address", json!("")),
        removed("OnchainFailedMissingFailure", &failed, "failure"),
        set("OnchainInvalidId", &negotiating, "id", json!("ab")),
        set(
            "OnchainInvalidRate",
            &negotiating,
            "fee_rate_sat_per_kvb",
            json!(0),
        ),
        set(
            "OnchainInvalidRate",
            &negotiating,
            "estimate_sat_per_kvb",
            json!(0),
        ),
        set(
            "OnchainNonFailedWithFailure",
            &confirming,
            "failure",
            json!(plain("conflicted")),
        ),
        set(
            "OnchainNonFailedWithFailure",
            &negotiating,
            "failure",
            json!(plain("conflicted")),
        ),
        removed(
            "OnchainSignedMissingConfirmations",
            &confirmed,
            "confirmations",
        ),
        removed("OnchainSignedMissingFee", &confirming, "fee_msat"),
        set("OnchainSignedMissingTxid", &conflicted, "txid", json!("")),
        removed("OnchainSignedMissingTxid", &confirmed, "txid"),
        set(
            "OnchainUnsignedWithSignedFields",
            &negotiating,
            "fee_msat",
            Value::Null,
        ),
        set(
            "OnchainUnsignedWithSignedFields",
            &failed,
            "txid",
            json!(hash("dd")),
        ),
        set("InvalidBumpId", &confirmed, "bump_id", json!("")),
        set(
            "InvalidBumpId",
            &confirmed,
            "bump_id",
            json!("g".repeat(32)),
        ),
        set(
            "OnchainUnsignedWithBumpId",
            &negotiating,
            "bump_id",
            json!("44".repeat(16)),
        ),
        set(
            "OnchainUnsignedWithBumpId",
            &failed,
            "bump_id",
            json!("44".repeat(16)),
        ),
        set("Malformed", &negotiating, "state", json!("broadcast")),
    ]
}

fn invalid_sends() -> Vec<Value> {
    let fits = json!(preflights().into_iter().next());
    let preflight = |kind: &str, field: &str, value: Value| {
        invalid(kind, "preflight", with(fits.clone(), |p| p[field] = value))
    };
    let estimated = json!(estimates().into_iter().next());
    vec![
        preflight("Malformed", "attempt", json!("third")),
        preflight("NotHex32", "payment_hash", json!("ab")),
        preflight("PreflightFitMismatch", "fit", Value::Null),
        preflight("PreflightHalfQuote", "max_fee_msat", Value::Null),
        invalid(
            "Malformed",
            "estimate",
            with(estimated.clone(), |e| e["status"] = json!("guessed")),
        ),
        invalid(
            "Malformed",
            "estimate",
            without(estimated.clone(), "fee_msat"),
        ),
        invalid("Malformed", "estimate", without(estimated, "max_fee_msat")),
    ]
}

fn invalid_onchain_preflights() -> Vec<Value> {
    let preflights = onchain_preflights();
    let splice_out = json!(preflights.first());
    let left_out = json!(preflights.last());
    let refused = |kind: &str, value: &Value, edit: fn(&mut Value)| {
        invalid(kind, "onchainPreflight", with(value.clone(), edit))
    };
    vec![
        refused("Malformed", &splice_out, |p| {
            p["source"] = json!("lightning");
        }),
        refused("Malformed", &splice_out, |p| p["amount_msat"] = json!("-1")),
        refused("Malformed", &splice_out, |p| p["fee_msat"] = json!("-1")),
        refused("Malformed", &splice_out, |p| {
            p["left_out"] = json!({ "locked_msat": "1", "unconfirmed_msat": "0" });
        }),
        refused("OnchainInvalidRate", &splice_out, |p| {
            p["fee_rate_sat_per_kvb"] = json!(0);
        }),
        refused("OnchainInvalidRate", &splice_out, |p| {
            p["estimate_sat_per_kvb"] = json!(0);
        }),
        refused("Malformed", &left_out, |p| {
            p["left_out"]["locked_msat"] = json!("-1");
        }),
        refused("Malformed", &left_out, |p| {
            p["left_out"]["unconfirmed_msat"] = json!("-1");
        }),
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
            "EventMissingClose",
            "event",
            event(EVENT_CHANNEL_CLOSED, removed("closing_type")),
        ),
        invalid(
            "EventWithUnexpectedClose",
            "event",
            event(EVENT_INVOICE_PAID, |d| d["channel_id"] = json!(hash("cc"))),
        ),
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
            "EventWithUnexpectedBumpId",
            "event",
            event(EVENT_INVOICE_PAID, |d| {
                d["bump_id"] = json!("44".repeat(16));
            }),
        ),
        invalid(
            "InvalidBumpId",
            "event",
            event(EVENT_ONCHAIN_PAYMENT_BUMP_FAILED, |d| {
                d["bump_id"] = json!("44");
            }),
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

fn invalid_closes() -> Vec<Value> {
    let accepted = json!(close_responses().first());
    let edited = |kind: &str, field: &str, value: Value| {
        invalid(
            kind,
            "closeChannel",
            with(accepted.clone(), |close| close[field] = value),
        )
    };
    vec![
        edited("EmptyField", "counterparty", json!("")),
        edited("Malformed", "requested_mode", json!("mutual")),
        edited("NotHex32", "channel_id", json!("c3")),
        invalid(
            "Malformed",
            "closeChannel",
            without(accepted, "requested_mode"),
        ),
    ]
}

fn invalid_activity() -> Vec<Value> {
    let pages = activity();
    let first = json!(pages.first());
    let entries: Vec<ActivityEntry> = activity_entries();
    let of = |id: &str| json!(entries.iter().find(|entry| entry.id == id));
    let page = |kind: &str, item: Value| {
        invalid(
            kind,
            "activity",
            json!({ "entries": [item], "checkpoint": null, "next": null }),
        )
    };
    let edited = |kind: &str, id: &str, field: &str, value: Value| {
        page(kind, with(of(id), |entry| entry[field] = value))
    };
    vec![
        edited(
            "ActivityFailureNotFailed",
            "ls_04",
            "status",
            json!("settled"),
        ),
        edited("ActivityId", "un_01", "id", json!("")),
        edited("CloseFieldRuledOut", "cc_01", "state", json!("closing")),
        edited(
            "CloseFieldRuledOut",
            "cc_02",
            "channel_balance_msat",
            json!("1"),
        ),
        edited("CloseFieldRuledOut", "cc_05", "close_loss_msat", json!("1")),
        edited("HalfAFunding", "cc_01", "funding_vout", Value::Null),
        edited("NotHex32", "lr_01", "payment_hash", json!("ab")),
        edited("EmptyField", "os_02", "address", json!("")),
        invalid(
            "EmptyField",
            "activity",
            with(first, |page| page["next"] = json!("")),
        ),
        edited("Malformed", "un_01", "status", json!("done")),
        edited("Malformed", "un_01", "delta_msat", json!("+1")),
        edited("Malformed", "un_01", "kind", json!("airdrop")),
        page("Malformed", without(of("lr_01"), "fee_msat")),
    ]
}

/// One fixture per invariant the page's decoders hold, named after the CLI's `InvalidResponse`
/// variant it shares, and the shapes no `tender-api` value has.
fn invalids() -> Vec<Value> {
    [
        invalid_activity(),
        invalid_balances(),
        invalid_closes(),
        invalid_events(),
        invalid_invoices(),
        invalid_onchain_payments(),
        invalid_onchain_preflights(),
        invalid_onchain_tiers(),
        invalid_others(),
        invalid_payments(),
        invalid_sends(),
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
    let config = Config::new(8080, false, &[]).unwrap();
    // The id `mac`'s own test pins.
    let id = "f1dfa5e09e5c1089be927973f2336d3eb19ef6274020e664431d2ba9b2175e06";
    assert_eq!(
        mac::link_id(&config, &Code::new(code)),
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
            "origin": "http://127.0.0.1:8080",
        },
    })
}

#[test]
fn the_pages_fixtures_are_what_tender_api_serializes() {
    json_fixture("activity", &activity());
    json_fixture("address", &address());
    json_fixture("balance", &balances());
    json_fixture("channels", &channels());
    json_fixture("close-channel", &close_responses());
    json_fixture("estimate", &estimates());
    json_fixture("events", &events());
    json_fixture("invalid", &invalids());
    json_fixture("invoices", &invoices());
    json_fixture(
        "lnurl-invoices",
        &[
            LnurlInvoice {
                invoice: "lnbcrt100n1p0testexact".to_string(),
                payment_hash: hash("aa"),
                amount_msat: msat(10_000_000),
                max_routing_fee_msat: msat(150_000),
                clamped: false,
                description: "Coffee at Alice's".to_string(),
            },
            LnurlInvoice {
                invoice: "lnbcrt500n1p0testclamped".to_string(),
                payment_hash: hash("bb"),
                amount_msat: msat(50_000_000),
                max_routing_fee_msat: msat(550_000),
                clamped: true,
                description: String::new(),
            },
        ],
    );
    json_fixture("made", &made());
    json_fixture(
        "node",
        &Node {
            id: format!("02{}", hash("ab")),
        },
    );
    json_fixture("onchain-payments", &onchain_payments());
    json_fixture("onchain-preflight", &onchain_preflights());
    json_fixture("onchain-sub-one", &sub_one_payments());
    json_fixture("onchain-tiers", &onchain_tiers());
    json_fixture("payments", &payments());
    json_fixture("preflight", &preflights());
    json_fixture("problems", &problems());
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
