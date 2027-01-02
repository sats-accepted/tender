//! Spec 01, The API: `/activity`, every change to the wallet's balance.

use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::Uri;
use tender_api::time::rfc3339;
use tender_api::{
    ActivityCheckpoint, ActivityCloseState, ActivityClosingType, ActivityEntry as WireEntry,
    ActivityKind as WireKind, ActivityPage as WirePage, ActivityPageItem, ActivitySpliceState,
    ActivityStatus as WireStatus, ActivityTxState, Failure, MsatString, OnchainPaymentState,
    ProblemDetails, SignedMsatString,
};
use tender_node::{
    ActivityArithmeticError, ActivityCursor, ActivityEntry, ActivityKind, ActivityPage,
    ActivityPageEntry, ActivityStatus, CheckpointSummary, CloseActivityStatus, ClosingType,
    OnchainActivityStatus, OnchainSendActivityStatus, PaymentId, Priced, SendFailure,
    SpliceInActivityStatus,
};

use super::Served;
use super::problem::Problem;
use super::query::{parse_cursor_query, query_problem};

fn status_wire(status: ActivityStatus) -> WireStatus {
    match status {
        ActivityStatus::Failed => WireStatus::Failed,
        ActivityStatus::Pending => WireStatus::Pending,
        ActivityStatus::Settled => WireStatus::Settled,
    }
}

fn tx_state_wire(status: OnchainActivityStatus) -> ActivityTxState {
    match status {
        OnchainActivityStatus::Confirmed => ActivityTxState::Confirmed,
        OnchainActivityStatus::Conflicted => ActivityTxState::Conflicted,
        OnchainActivityStatus::Unconfirmed => ActivityTxState::Unconfirmed,
    }
}

pub(super) fn closing_type_wire(closing_type: ClosingType) -> ActivityClosingType {
    match closing_type {
        ClosingType::Cooperative { .. } => ActivityClosingType::Cooperative,
        ClosingType::LocalForce => ActivityClosingType::LocalForce,
        ClosingType::Other => ActivityClosingType::Other,
        ClosingType::RemoteForce => ActivityClosingType::RemoteForce,
        ClosingType::Revoked => ActivityClosingType::Revoked,
    }
}

fn send_failure_wire(reason: SendFailure) -> Failure {
    Failure {
        reason: reason.code().to_string(),
        withheld_msat: None,
        quoted_msat: None,
    }
}

/// Why the wire cannot carry an entry the wallet read.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub(super) enum EntryWireError {
    #[error(transparent)]
    Arithmetic(#[from] ActivityArithmeticError),
    #[error("Lightning send {payment_id} has no payment hash yet")]
    NoPaymentHash { payment_id: PaymentId },
}

#[expect(clippy::too_many_lines, reason = "one arm per kind of entry")]
fn kind_wire(kind: &ActivityKind) -> Result<WireKind, EntryWireError> {
    Ok(match kind {
        ActivityKind::AnchorBump {
            channel_id,
            confirmations,
            fee,
            is_canonical: _,
            status,
            txid,
        } => WireKind::AnchorBump {
            channel_id: channel_id.map(|id| id.to_string()),
            confirmations: *confirmations,
            fee_msat: fee.map(MsatString),
            state: tx_state_wire(*status),
            txid: txid.to_string(),
        },
        ActivityKind::ChannelClose {
            channel_id,
            claimed,
            closing_type,
            fee,
            funding_txo,
            status,
            unlock_height,
        } => WireKind::ChannelClose {
            channel_id: channel_id.to_string(),
            closing_type: closing_type_wire(*closing_type),
            channel_balance_msat: closing_type.channel_balance().map(MsatString),
            claimed_msat: SignedMsatString(*claimed),
            fee_msat: fee.map(MsatString),
            close_loss_msat: kind.close_loss()?.map(SignedMsatString),
            funding_txid: funding_txo.map(|outpoint| outpoint.txid.to_string()),
            funding_vout: funding_txo.map(|outpoint| outpoint.vout),
            state: match status {
                CloseActivityStatus::Closing => ActivityCloseState::Closing,
                CloseActivityStatus::Settled => ActivityCloseState::Settled,
            },
            unlock_height: *unlock_height,
        },
        ActivityKind::LnReceive {
            amount,
            fee,
            payment_hash,
            payment_id: _,
        } => WireKind::LnReceive {
            amount_msat: MsatString(*amount),
            fee_msat: MsatString(*fee),
            payment_hash: payment_hash.to_string(),
        },
        ActivityKind::LnSend {
            amount,
            failure,
            fee,
            payment_hash,
            payment_id,
            status: _,
        } => WireKind::LnSend {
            amount_msat: MsatString(*amount),
            failure: failure.map(send_failure_wire),
            fee_msat: fee.map(MsatString),
            payment_hash: payment_hash
                .ok_or(EntryWireError::NoPaymentHash {
                    payment_id: *payment_id,
                })?
                .to_string(),
        },
        ActivityKind::OnchainDeposit {
            amount,
            confirmations,
            in_balance: _,
            payment_id: _,
            status,
            txid,
        } => WireKind::OnchainDeposit {
            amount_msat: MsatString(*amount),
            confirmations: *confirmations,
            state: tx_state_wire(*status),
            txid: txid.to_string(),
        },
        ActivityKind::OnchainSend {
            address,
            amount,
            confirmations,
            fee,
            id,
            is_canonical: _,
            returned_to_wallet,
            status,
            txid,
        } => WireKind::OnchainSend {
            onchain_payment_id: id.to_string(),
            address: address.clone(),
            amount_msat: amount.map(MsatString),
            fee_msat: fee.map(MsatString),
            returned_msat: MsatString(*returned_to_wallet),
            confirmations: *confirmations,
            state: match status {
                OnchainSendActivityStatus::Confirmed => OnchainPaymentState::Confirmed,
                OnchainSendActivityStatus::Confirming => OnchainPaymentState::Confirming,
                OnchainSendActivityStatus::Conflicted => OnchainPaymentState::Conflicted,
                OnchainSendActivityStatus::Failed => OnchainPaymentState::Failed,
                OnchainSendActivityStatus::Negotiating => OnchainPaymentState::Negotiating,
            },
            txid: txid.map(|txid| txid.to_string()),
        },
        ActivityKind::SpliceIn {
            added,
            confirmations,
            fee,
            status,
            txid,
            user_splice_id: _,
        } => WireKind::SpliceIn {
            added_msat: MsatString(*added),
            confirmations: *confirmations,
            fee_msat: MsatString(*fee),
            state: match status {
                SpliceInActivityStatus::Confirmed => ActivitySpliceState::Confirmed,
                SpliceInActivityStatus::Conflicted => ActivitySpliceState::Conflicted,
                SpliceInActivityStatus::Failed => ActivitySpliceState::Failed,
                SpliceInActivityStatus::Unconfirmed => ActivitySpliceState::Unconfirmed,
            },
            txid: txid.map(|txid| txid.to_string()),
        },
        ActivityKind::Unattributed {
            delta: _,
            episode: _,
        } => WireKind::Unattributed {},
    })
}

fn entry_wire(entry: &ActivityEntry) -> Result<WireEntry, EntryWireError> {
    Ok(WireEntry {
        id: entry.id().to_string(),
        created_at: rfc3339(Duration::from_secs(entry.created_at_secs)),
        status: status_wire(entry.status()),
        delta_msat: match entry.net_delta()? {
            Priced::Known(delta) => Some(SignedMsatString(delta)),
            Priced::Unknown => None,
        },
        finalized: entry.finalized,
        kind: kind_wire(&entry.kind)?,
    })
}

fn item_wire(item: ActivityPageEntry) -> ActivityPageItem {
    match item {
        ActivityPageEntry::Entry(entry) => match entry_wire(&entry) {
            Ok(wire) => ActivityPageItem::Entry(Box::new(wire)),
            Err(error) => ActivityPageItem::Problem {
                id: Some(entry.id().to_string()),
                problem: Box::new(Problem::from(error).details()),
            },
        },
        ActivityPageEntry::Problem { error, id, key: _ } => ActivityPageItem::Problem {
            id: id.map(|id| id.to_string()),
            problem: Box::new(Problem::from(error).details()),
        },
    }
}

fn checkpoint_wire(checkpoint: CheckpointSummary) -> ActivityCheckpoint {
    ActivityCheckpoint {
        opening_balance_msat: checkpoint.opening_balance.map(SignedMsatString),
        checkpoint_balance_msat: SignedMsatString(checkpoint.checkpoint_balance),
        checkpoint_count: checkpoint.checkpoint_count,
        updated_at: rfc3339(Duration::from_secs(checkpoint.updated_at_secs)),
    }
}

fn page_wire(page: ActivityPage<ActivityPageEntry>) -> WirePage {
    WirePage {
        entries: page.entries.into_iter().map(item_wire).collect(),
        checkpoint: page.checkpoint.map(checkpoint_wire),
        next: page.next.map(|cursor| cursor.to_string()),
    }
}

#[utoipa::path(
    get,
    path = "/activity",
    params(("cursor" = Option<String>, Query, description = "Opaque cursor from a previous page's `next` field")),
    responses(
        (status = OK, body = WirePage),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn list(
    State(served): State<Served>,
    uri: Uri,
) -> Result<Json<WirePage>, Problem> {
    let cursor = parse_cursor_query::<ActivityCursor>(uri.query()).map_err(query_problem)?;
    let page = served.wallet.activity(cursor).await?;
    Ok(Json(page_wire(page)))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tender_node::{
        ActivityEntryError, ActivityId, CursorError, LnSendActivityStatus, Msat, PaymentHash,
        SignedMsat,
    };

    use super::super::query::QueryError;
    use super::*;

    fn receive(created_at_secs: u64) -> ActivityEntry {
        ActivityEntry {
            created_at_secs,
            finalized: true,
            kind: ActivityKind::LnReceive {
                amount: Msat(1_000),
                fee: Msat(0),
                payment_hash: PaymentHash([7; 32]),
                payment_id: PaymentId([7; 32]),
            },
        }
    }

    fn close(claimed: SignedMsat, pre: Msat) -> ActivityEntry {
        ActivityEntry {
            created_at_secs: 0,
            finalized: true,
            kind: ActivityKind::ChannelClose {
                channel_id: tender_node::ChannelId([0xcc; 32]),
                claimed,
                closing_type: ClosingType::Cooperative {
                    channel_balance: Some(pre),
                },
                fee: Some(Msat(0)),
                funding_txo: None,
                status: CloseActivityStatus::Settled,
                unlock_height: None,
            },
        }
    }

    fn read(page: ActivityPage<ActivityPageEntry>) -> Value {
        serde_json::to_value(page_wire(page)).unwrap()
    }

    #[test]
    fn an_empty_feed_is_one_page_with_no_checkpoint() {
        let page = ActivityPage {
            entries: Vec::new(),
            checkpoint: None,
            next: None,
        };
        assert_eq!(
            read(page),
            json!({"entries": [], "checkpoint": null, "next": null})
        );
    }

    #[test]
    fn a_page_keeps_its_order_and_names_the_next() {
        let encoded = read(ActivityPage {
            entries: vec![
                ActivityPageEntry::Entry(receive(60)),
                ActivityPageEntry::Entry(close(SignedMsat(3_000), Msat(5_000))),
            ],
            checkpoint: None,
            next: Some(ActivityCursor::new(b"10".to_vec()).unwrap()),
        });
        assert_eq!(encoded["next"], "activity.3130");
        assert_eq!(
            encoded["entries"][0],
            json!({
                "id": format!("lr_{}", "07".repeat(32)),
                "created_at": "1970-01-01T00:01:00Z",
                "status": "settled",
                "delta_msat": "1000",
                "finalized": true,
                "kind": "ln_receive",
                "amount_msat": "1000",
                "fee_msat": "0",
                "payment_hash": "07".repeat(32),
            })
        );
        assert_eq!(encoded["entries"][1]["delta_msat"], "-2000");
        assert_eq!(encoded["entries"][1]["close_loss_msat"], "2000");
    }

    #[test]
    fn the_last_page_carries_the_checkpoint() {
        let encoded = read(ActivityPage {
            entries: Vec::new(),
            checkpoint: Some(CheckpointSummary {
                opening_balance: Some(SignedMsat(10)),
                checkpoint_balance: SignedMsat(-4),
                checkpoint_count: 50,
                updated_at_secs: 60,
            }),
            next: None,
        });
        assert_eq!(
            encoded["checkpoint"],
            json!({
                "opening_balance_msat": "10",
                "checkpoint_balance_msat": "-4",
                "checkpoint_count": 50,
                "updated_at": "1970-01-01T00:01:00Z",
            })
        );
    }

    #[test]
    fn an_unreadable_or_unpriceable_entry_is_a_problem_beside_the_others() {
        let id = ActivityId::LnReceive(PaymentId([9; 32]));
        let overflowing = close(SignedMsat(i128::MIN), Msat(1));
        let overflowing_id = overflowing.id().to_string();
        let unreadable = |id| ActivityEntryError::CorruptRecord {
            id,
            key: id.to_string(),
            source: tender_node::ActivityDecodeError::Empty,
        };
        let encoded = read(ActivityPage {
            entries: vec![
                ActivityPageEntry::Problem {
                    error: unreadable(id),
                    id: Some(id),
                    key: id.to_string(),
                },
                ActivityPageEntry::Entry(overflowing),
                ActivityPageEntry::Entry(receive(0)),
            ],
            checkpoint: None,
            next: None,
        });
        for (at, id) in [(0, id.to_string()), (1, overflowing_id)] {
            let item = &encoded["entries"][at];
            assert_eq!(item["id"], id);
            assert_eq!(item["problem"]["type"], "/problems/activity-unreadable");
            assert_eq!(item["problem"]["status"], 500);
        }
        assert_eq!(encoded["entries"][2]["kind"], "ln_receive");
    }

    #[test]
    fn a_send_without_a_hash_is_a_problem_and_never_shows_its_id_as_one() {
        let send = |payment_hash| ActivityEntry {
            created_at_secs: 0,
            finalized: false,
            kind: ActivityKind::LnSend {
                amount: Msat(1_000),
                failure: None,
                fee: None,
                payment_hash,
                payment_id: PaymentId([0xb1; 32]),
                status: LnSendActivityStatus::Pending,
            },
        };
        assert_eq!(
            entry_wire(&send(None)),
            Err(EntryWireError::NoPaymentHash {
                payment_id: PaymentId([0xb1; 32]),
            })
        );
        let encoded = read(ActivityPage {
            entries: vec![
                ActivityPageEntry::Entry(send(None)),
                ActivityPageEntry::Entry(send(Some(PaymentHash([7; 32])))),
            ],
            checkpoint: None,
            next: None,
        });
        let id = format!("ls_{}", "b1".repeat(32));
        let problem = &encoded["entries"][0];
        assert_eq!(problem["id"], id);
        assert_eq!(problem["problem"]["type"], "/problems/activity-unreadable");
        assert_eq!(problem["problem"]["status"], 500);
        assert_eq!(problem.get("payment_hash"), None);
        assert_eq!(encoded["entries"][1]["id"], id);
        assert_eq!(encoded["entries"][1]["payment_hash"], "07".repeat(32));
    }

    #[test]
    fn activity_query_takes_only_an_activity_cursor() {
        let parse = |query| parse_cursor_query::<ActivityCursor>(Some(query));
        assert_eq!(
            parse("cursor=activity.3132"),
            Ok(Some(ActivityCursor::new(b"12".to_vec()).unwrap()))
        );
        for (raw, expected, slug) in [
            (
                "cursor=invoices.31",
                QueryError::InvalidCursor(CursorError::WrongPrefix {
                    cursor: "invoices.31".to_string(),
                    expected: ActivityCursor::PREFIX,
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
        ] {
            let error = parse(raw).unwrap_err();
            assert_eq!(error, expected, "{raw}");
            let details = query_problem(error).details();
            assert_eq!(
                (details.status, details.kind.as_str()),
                (400, slug),
                "{raw}"
            );
        }
    }
}
