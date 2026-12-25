//! Spec 01, The API: `/invoices`, the invoices the wallet makes and what each is now.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::header::LOCATION;
use axum::http::{HeaderName, StatusCode, Uri};
use tender_api::hex::bytes32;
use tender_api::time::rfc3339;
use tender_api::{
    Invoice as InvoiceResource, InvoiceEntry as WireInvoiceEntry, InvoiceState as WireInvoiceState,
    Invoices, MsatString, NewInvoice, ProblemDetails,
};
use tender_core::amount::Msat;
use tender_core::invoice::{DEFAULT_EXPIRY_SECS, receive_qr};
use tender_node::{
    CursorError, Invoice, InvoiceCursor, InvoiceEntry, InvoicePage, InvoiceState, PaymentHash,
    Receivable,
};

use super::Served;
use super::body::Body;
use super::events::failed_back_wire;
use super::problem::{HttpProblem, Problem};

/// `invoice` on the wire, with `lsp_fee` only in the response that made it.
fn invoice_wire(invoice: &Invoice, lsp_fee: Option<Msat>) -> InvoiceResource {
    let description = invoice.description();
    let bolt11 = invoice.bolt11();
    let (state, paid, failure) = match invoice.state() {
        InvoiceState::Expired => (WireInvoiceState::Expired, None, None),
        InvoiceState::Open { failure } => (WireInvoiceState::Open, None, failure),
        InvoiceState::Paid(paid) => (WireInvoiceState::Paid, Some(paid), None),
    };
    InvoiceResource {
        payment_hash: bolt11.payment_hash().to_string(),
        amount_msat: bolt11
            .amount_milli_satoshis()
            .map(|msat| MsatString(Msat(msat))),
        description,
        expires_at: bolt11.expires_at().map(rfc3339),
        bolt11: invoice.as_str().to_owned(),
        qr: receive_qr(invoice.as_str()),
        state,
        received_msat: paid.map(|paid| MsatString(paid.received)),
        withheld_msat: paid.map(|paid| MsatString(paid.withheld)),
        lsp_fee_msat: lsp_fee.map(MsatString),
        failure: failure.map(failed_back_wire),
    }
}

/// The payment hash a path names, in lowercase hex.
pub(super) fn payment_hash(hex: &str) -> Option<PaymentHash> {
    bytes32(hex).map(PaymentHash)
}

pub(super) fn path_of(payment_hash: PaymentHash) -> String {
    format!("/invoices/{payment_hash}")
}

#[utoipa::path(
    post,
    path = "/invoices",
    request_body = NewInvoice,
    responses(
        (status = CREATED, body = InvoiceResource, headers(("Location" = String))),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNPROCESSABLE_ENTITY, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn create(
    State(served): State<Served>,
    Body(request): Body<NewInvoice>,
) -> Result<(StatusCode, [(HeaderName, String); 1], Json<InvoiceResource>), Problem> {
    let Receivable {
        invoice: bolt11,
        lsp_fee,
    } = served
        .wallet
        .receive(
            request.amount_msat.0,
            &request.description,
            request.expiry_secs.unwrap_or(DEFAULT_EXPIRY_SECS),
        )
        .await?;
    let location = path_of(bolt11.payment_hash());
    let invoice = Invoice::new(bolt11, InvoiceState::Open { failure: None });
    Ok((
        StatusCode::CREATED,
        [(LOCATION, location)],
        Json(invoice_wire(&invoice, Some(lsp_fee))),
    ))
}

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
enum QueryError {
    #[error("query parameter {name:?} appears more than once")]
    DuplicateParameter { name: String },
    #[error(transparent)]
    InvalidCursor(CursorError),
    #[error("query string {query:?} is malformed")]
    Malformed { query: String },
    #[error("unknown query parameter {name:?}")]
    UnknownParameter { name: String },
}

fn percent_decode(raw: &str) -> Option<String> {
    let hex = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    };
    let mut bytes = raw.bytes();
    let mut out = Vec::with_capacity(raw.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hi = hex(bytes.next()?)?;
            let lo = hex(bytes.next()?)?;
            out.push((hi << 4) | lo);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).ok()
}

fn parse_invoice_query(query: Option<&str>) -> Result<Option<InvoiceCursor>, QueryError> {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return Ok(None);
    };
    let mut cursor = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            return Err(QueryError::Malformed {
                query: query.to_string(),
            });
        }
        let (raw_key, raw_value) = pair.split_once('=').ok_or_else(|| QueryError::Malformed {
            query: query.to_string(),
        })?;
        let key = percent_decode(raw_key).ok_or_else(|| QueryError::Malformed {
            query: query.to_string(),
        })?;
        let value = percent_decode(raw_value).ok_or_else(|| QueryError::Malformed {
            query: query.to_string(),
        })?;
        if key != "cursor" {
            return Err(QueryError::UnknownParameter { name: key });
        }
        if cursor.is_some() {
            return Err(QueryError::DuplicateParameter { name: key });
        }
        cursor = Some(
            value
                .parse::<InvoiceCursor>()
                .map_err(QueryError::InvalidCursor)?,
        );
    }
    Ok(cursor)
}

fn query_problem(error: QueryError) -> Problem {
    match error {
        other @ (QueryError::DuplicateParameter { .. }
        | QueryError::Malformed { .. }
        | QueryError::UnknownParameter { .. }) => {
            Problem::http_because(HttpProblem::MalformedQuery, &other)
        }
        QueryError::InvalidCursor(source) => {
            Problem::http_because(HttpProblem::InvalidCursor, &source)
        }
    }
}

fn entry_wire(entry: InvoiceEntry) -> WireInvoiceEntry {
    match entry {
        InvoiceEntry::Invoice {
            created_at,
            invoice,
        } => WireInvoiceEntry::Invoice {
            path: path_of(invoice.bolt11().payment_hash()),
            created_at: rfc3339(created_at),
            invoice: Box::new(invoice_wire(&invoice, None)),
        },
        InvoiceEntry::Problem {
            created_at,
            error,
            payment_hash,
        } => WireInvoiceEntry::Problem {
            path: payment_hash.map(path_of),
            created_at: created_at.map(rfc3339),
            problem: Box::new(Problem::from(error).details()),
        },
    }
}

fn page_wire(page: InvoicePage) -> Invoices {
    Invoices {
        entries: page.entries.into_iter().map(entry_wire).collect(),
        next: page.next.map(|cursor| cursor.to_string()),
    }
}

#[utoipa::path(
    get,
    path = "/invoices",
    params(("cursor" = Option<String>, Query, description = "Opaque cursor from a previous page's `next` field")),
    responses(
        (status = OK, body = Invoices),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn list(
    State(served): State<Served>,
    uri: Uri,
) -> Result<Json<Invoices>, Problem> {
    let cursor = parse_invoice_query(uri.query()).map_err(query_problem)?;
    let page = served.wallet.invoices(cursor).await?;
    Ok(Json(page_wire(page)))
}

#[utoipa::path(
    get,
    path = "/invoices/{payment_hash}",
    params(("payment_hash" = String, Path, description = "The invoice's payment hash, as lowercase hex")),
    responses(
        (status = OK, body = InvoiceResource),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn read(
    State(served): State<Served>,
    Path(hex): Path<String>,
) -> Result<Json<InvoiceResource>, Problem> {
    let not_found = || Problem::http(HttpProblem::NotFound);
    let payment_hash = payment_hash(&hex).ok_or_else(not_found)?;
    let invoice = served
        .wallet
        .invoice(payment_hash)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(invoice_wire(&invoice, None)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_liquidity_fee_limit_in_the_request_is_refused_as_the_daemon_sets_it() {
        for field in [
            r#""max_liquidity_fee_msat":"1000""#,
            r#""max_liquidity_fee_ppm":100"#,
        ] {
            let json = format!(r#"{{"amount_msat":"1000",{field}}}"#);
            assert!(
                serde_json::from_str::<NewInvoice>(&json).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn a_field_the_request_does_not_know_refuses_it() {
        assert!(
            serde_json::from_str::<NewInvoice>(r#"{"amount_msat":"1000","amount":"1"}"#).is_err()
        );
    }

    fn bolt11() -> tender_node::Bolt11Invoice {
        use ldk_node::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use ldk_node::lightning_invoice::{Currency, InvoiceBuilder};
        use ldk_node::lightning_types::payment::PaymentSecret;
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("coffee".to_string())
            .payment_hash(PaymentHash([7; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(50_000_000)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
    }

    #[test]
    fn an_invoice_names_what_arrived_only_once_it_is_paid() {
        let read = |state| {
            serde_json::to_value(invoice_wire(&Invoice::new(bolt11(), state), None)).unwrap()
        };
        let open = read(InvoiceState::Open { failure: None });
        assert_eq!(open["state"], "open");
        assert!(open.get("received_msat").is_none() && open.get("withheld_msat").is_none());
        let expired = read(InvoiceState::Expired);
        assert!(expired.get("received_msat").is_none());
        let paid = read(InvoiceState::Paid(tender_node::Paid {
            received: Msat(49_000_000),
            withheld: Msat(1_000_000),
        }));
        assert_eq!(paid["state"], "paid");
        assert_eq!(paid["received_msat"], "49000000");
        assert_eq!(paid["withheld_msat"], "1000000");
    }

    #[test]
    fn an_invoice_carries_the_text_of_its_qr_code() {
        let invoice = Invoice::new(bolt11(), InvoiceState::Open { failure: None });
        let read = serde_json::to_value(invoice_wire(&invoice, None)).unwrap();
        let served = read["bolt11"].as_str().unwrap();
        assert!(served.starts_with("lnbcrt"), "{served}");
        assert_eq!(
            read["qr"],
            format!("bitcoin:?lightning={}", served.to_ascii_uppercase())
        );
    }

    #[test]
    fn the_lsp_fee_is_in_the_response_that_made_the_invoice_and_no_read_of_it() {
        let open = || Invoice::new(bolt11(), InvoiceState::Open { failure: None });
        let made = serde_json::to_value(invoice_wire(&open(), Some(Msat(500_000)))).unwrap();
        assert_eq!(made["lsp_fee_msat"], "500000");
        let over_a_channel = serde_json::to_value(invoice_wire(&open(), Some(Msat(0)))).unwrap();
        assert_eq!(over_a_channel["lsp_fee_msat"], "0");
        let read = serde_json::to_value(invoice_wire(&open(), None)).unwrap();
        assert!(read.get("lsp_fee_msat").is_none(), "{read}");
    }

    #[test]
    fn a_path_names_a_payment_hash_in_lowercase_hex() {
        assert_eq!(payment_hash(&"07".repeat(32)), Some(PaymentHash([7; 32])));
        assert_eq!(payment_hash(&"AB".repeat(32)), None);
    }

    #[test]
    fn an_open_invoice_says_why_its_latest_payment_was_failed_back() {
        let overcharged = tender_node::FailedBack::Overcharged {
            withheld: Msat(2_000_000),
            quoted: Msat(1_000_000),
        };
        let open = serde_json::to_value(invoice_wire(
            &Invoice::new(
                bolt11(),
                InvoiceState::Open {
                    failure: Some(overcharged),
                },
            ),
            None,
        ))
        .unwrap();
        assert_eq!(
            open["failure"],
            serde_json::json!({
                "reason": "lsp_overcharged",
                "withheld_msat": "2000000",
                "quoted_msat": "1000000"
            })
        );
        let expired = serde_json::to_value(invoice_wire(
            &Invoice::new(bolt11(), InvoiceState::Expired),
            None,
        ))
        .unwrap();
        assert!(expired.get("failure").is_none());
    }

    #[test]
    fn invoice_query_accepts_only_one_valid_cursor_parameter() {
        assert_eq!(parse_invoice_query(None), Ok(None));
        assert_eq!(parse_invoice_query(Some("")), Ok(None));
        assert_eq!(
            parse_invoice_query(Some("cursor=invoices.3132")),
            Ok(Some(InvoiceCursor::new(b"12".to_vec()).unwrap()))
        );
        assert_eq!(
            parse_invoice_query(Some("cursor=invoices%2E3132")),
            Ok(Some(InvoiceCursor::new(b"12".to_vec()).unwrap()))
        );
        for (raw, expected_error, slug) in [
            (
                "cursor=payments.31",
                QueryError::InvalidCursor(CursorError::WrongPrefix {
                    cursor: "payments.31".to_string(),
                    expected: InvoiceCursor::PREFIX,
                }),
                "/problems/invalid-cursor",
            ),
            (
                "cursor=invoices.zz",
                QueryError::InvalidCursor(CursorError::InvalidHex {
                    byte: b'z',
                    offset: 0,
                }),
                "/problems/invalid-cursor",
            ),
            (
                "cursor=",
                QueryError::InvalidCursor(CursorError::WrongPrefix {
                    cursor: String::new(),
                    expected: InvoiceCursor::PREFIX,
                }),
                "/problems/invalid-cursor",
            ),
            (
                "limit=10",
                QueryError::UnknownParameter {
                    name: "limit".to_string(),
                },
                "/problems/malformed-query",
            ),
            (
                "cursor=invoices.31&cursor=invoices.32",
                QueryError::DuplicateParameter {
                    name: "cursor".to_string(),
                },
                "/problems/malformed-query",
            ),
            (
                "cursor",
                QueryError::Malformed {
                    query: "cursor".to_string(),
                },
                "/problems/malformed-query",
            ),
            (
                "cursor=invoices%ZZ",
                QueryError::Malformed {
                    query: "cursor=invoices%ZZ".to_string(),
                },
                "/problems/malformed-query",
            ),
        ] {
            let error = parse_invoice_query(Some(raw)).unwrap_err();
            assert_eq!(error, expected_error, "{raw}");
            let details = query_problem(error).details();
            assert_eq!(
                (details.status, details.kind.as_str()),
                (400, slug),
                "{raw}"
            );
        }
    }

    #[test]
    fn page_wire_maps_invoices_and_problem_entries() {
        let invoice = Invoice::new(bolt11(), InvoiceState::Open { failure: None });
        let hash = invoice.bolt11().payment_hash();
        let created_at = invoice.bolt11().duration_since_epoch();
        let page = InvoicePage {
            entries: vec![
                InvoiceEntry::Invoice {
                    created_at,
                    invoice,
                },
                InvoiceEntry::Problem {
                    created_at: None,
                    error: tender_node::InvoiceEntryError::InvalidKey {
                        key: "bad-key".to_string(),
                    },
                    payment_hash: None,
                },
                InvoiceEntry::Problem {
                    created_at: Some(created_at),
                    error: tender_node::InvoiceEntryError::ClaimInProgress { payment_hash: hash },
                    payment_hash: Some(hash),
                },
            ],
            next: Some(InvoiceCursor::new(b"10".to_vec()).unwrap()),
        };
        let encoded = serde_json::to_value(page_wire(page)).unwrap();
        assert_eq!(encoded["entries"][0]["path"], path_of(hash));
        assert_eq!(encoded["entries"][0]["created_at"], rfc3339(created_at));
        assert_eq!(encoded["entries"][0]["invoice"]["state"], "open");
        assert!(encoded["entries"][1].get("path").is_none());
        assert_eq!(encoded["entries"][1]["created_at"], serde_json::Value::Null);
        assert_eq!(
            encoded["entries"][1]["problem"]["type"],
            "/problems/invoice-unreadable"
        );
        assert_eq!(encoded["entries"][2]["path"], path_of(hash));
        assert_eq!(
            encoded["entries"][2]["problem"]["type"],
            "/problems/claim-in-progress"
        );
        assert_eq!(encoded["entries"][2]["problem"]["status"], 503);
        assert_eq!(encoded["next"], "invoices.3130");
    }

    #[test]
    fn max_description_page_of_50_invoices_fits_under_web_bridge_limit() {
        use ldk_node::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use ldk_node::lightning_invoice::{Currency, InvoiceBuilder};
        use ldk_node::lightning_types::payment::PaymentSecret;
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let max_desc = "a".repeat(639);
        let overcharged = tender_node::FailedBack::Overcharged {
            withheld: Msat(2_000_000),
            quoted: Msat(1_000_000),
        };
        let entries = (0_u8..50)
            .map(|i| {
                let bolt11 = InvoiceBuilder::new(Currency::Regtest)
                    .description(max_desc.clone())
                    .payment_hash(PaymentHash([i; 32]))
                    .payment_secret(PaymentSecret([i; 32]))
                    .current_timestamp()
                    .expiry_time(std::time::Duration::from_secs(3_600))
                    .min_final_cltv_expiry_delta(144)
                    .amount_milli_satoshis(50_000_000)
                    .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
                    .unwrap();
                let created_at = bolt11.duration_since_epoch();
                let state = if i % 2 == 0 {
                    InvoiceState::Paid(tender_node::Paid {
                        received: Msat(49_500_000),
                        withheld: Msat(500_000),
                    })
                } else {
                    InvoiceState::Open {
                        failure: Some(overcharged),
                    }
                };
                InvoiceEntry::Invoice {
                    created_at,
                    invoice: Invoice::new(bolt11, state),
                }
            })
            .collect();
        let json = serde_json::to_vec(&page_wire(InvoicePage {
            entries,
            next: Some(InvoiceCursor::new(b"100".to_vec()).unwrap()),
        }))
        .unwrap();
        assert!(
            json.len() < 1_048_576,
            "50 max-description invoices serialized to {} bytes",
            json.len()
        );
    }
}
