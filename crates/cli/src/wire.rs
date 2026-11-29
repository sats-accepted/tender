//! Spec 01, The API: the resources and events the CLI reads, as the daemon writes them.

use std::fmt;
use std::time::Duration;

use serde::Deserialize;
use serde::de::{self, Deserializer};
use wallet_core::amount::Msat;
use wallet_core::time::parse_rfc3339;

/// An amount on the wire: a string of decimal digits, so no JSON reader rounds it.
fn msat<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Msat, D::Error> {
    String::deserialize(deserializer)?
        .parse()
        .map_err(de::Error::custom)
}

/// An amount that may be absent or null.
fn maybe_msat<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Msat>, D::Error> {
    #[derive(Deserialize)]
    struct Digits(#[serde(deserialize_with = "msat")] Msat);
    Ok(Option::<Digits>::deserialize(deserializer)?.map(|Digits(amount)| amount))
}

/// A time on the wire, as RFC 3339 in UTC, or null.
fn maybe_time<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Duration>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|text| parse_rfc3339(&text).map_err(de::Error::custom))
        .transpose()
}

/// An amount the daemon may leave out, as the CLI prints it.
pub fn shown(amount: Option<Msat>) -> String {
    amount.map_or_else(|| "unknown".to_string(), |amount| amount.to_string())
}

#[derive(Deserialize)]
pub struct Node {
    pub id: String,
}

#[derive(Deserialize)]
pub struct Balance {
    #[serde(deserialize_with = "msat")]
    pub spendable_msat: Msat,
    #[serde(deserialize_with = "msat")]
    pub pending_msat: Msat,
    pub uncounted: bool,
    #[serde(default, deserialize_with = "maybe_time")]
    pub synced_at: Option<Duration>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ChannelState {
    Closing,
    Offline,
    Opening,
    Usable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Commitments {
    Anchors,
    Other,
    ZeroFee,
}

/// A channel as the daemon writes it, before it is checked.
#[derive(Deserialize)]
struct ChannelFields {
    channel_id: String,
    counterparty: String,
    state: ChannelState,
    #[serde(deserialize_with = "msat")]
    capacity_msat: Msat,
    #[serde(deserialize_with = "msat")]
    spendable_msat: Msat,
    #[serde(deserialize_with = "msat")]
    receivable_msat: Msat,
    funding_txid: Option<String>,
    funding_vout: Option<u32>,
    confirmations: Option<u32>,
    zero_conf: Option<bool>,
    commitments: Option<Commitments>,
}

/// A channel the daemon listed.
#[derive(Debug, Deserialize)]
#[serde(try_from = "ChannelFields")]
pub struct Channel {
    pub id: String,
    pub counterparty: String,
    pub state: ChannelState,
    pub capacity: Msat,
    pub spendable: Msat,
    pub receivable: Msat,
    pub funding: Option<Funding>,
    pub zero_conf: Option<bool>,
    pub commitments: Option<Commitments>,
}

/// The output that funds a channel, and its confirmations where the daemon knows them.
#[derive(Debug)]
pub struct Funding {
    pub txid: String,
    pub vout: u32,
    pub confirmations: Option<u32>,
}

/// A channel whose funding names its transaction or its output without the other.
#[derive(Debug, thiserror::Error)]
#[error("channel {channel_id} names a funding txid or vout without the other")]
pub struct HalfAFunding {
    channel_id: String,
}

impl TryFrom<ChannelFields> for Channel {
    type Error = HalfAFunding;

    fn try_from(fields: ChannelFields) -> Result<Self, HalfAFunding> {
        let funding = match (fields.funding_txid, fields.funding_vout) {
            (Some(txid), Some(vout)) => Some(Funding {
                txid,
                vout,
                confirmations: fields.confirmations,
            }),
            (None, None) => None,
            _ => {
                return Err(HalfAFunding {
                    channel_id: fields.channel_id,
                });
            }
        };
        Ok(Self {
            id: fields.channel_id,
            counterparty: fields.counterparty,
            state: fields.state,
            capacity: fields.capacity_msat,
            spendable: fields.spendable_msat,
            receivable: fields.receivable_msat,
            funding,
            zero_conf: fields.zero_conf,
            commitments: fields.commitments,
        })
    }
}

#[derive(Deserialize)]
pub struct Channels {
    pub channels: Vec<Channel>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum InvoiceState {
    Expired,
    Open,
    Paid,
}

#[derive(Deserialize)]
pub struct Invoice {
    pub bolt11: String,
    pub state: InvoiceState,
    #[serde(default, deserialize_with = "maybe_msat")]
    pub received_msat: Option<Msat>,
    #[serde(default, deserialize_with = "maybe_msat")]
    pub withheld_msat: Option<Msat>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PaymentState {
    Failed,
    Pending,
    Succeeded,
}

#[derive(Deserialize)]
pub struct Payment {
    #[serde(default, deserialize_with = "maybe_msat")]
    pub amount_msat: Option<Msat>,
    pub state: PaymentState,
    #[serde(default, deserialize_with = "maybe_msat")]
    pub fee_msat: Option<Msat>,
    #[serde(default)]
    pub failure: Option<Failure>,
}

/// Why a payment failed: the daemon's reason code, with what the LSP withheld and quoted where
/// that is why.
#[derive(Debug, Deserialize)]
pub struct Failure {
    pub reason: String,
    #[serde(default, deserialize_with = "maybe_msat")]
    pub withheld_msat: Option<Msat>,
    #[serde(default, deserialize_with = "maybe_msat")]
    pub quoted_msat: Option<Msat>,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.reason)?;
        if let Some(withheld) = self.withheld_msat {
            write!(f, ", the LSP withheld {withheld}")?;
        }
        if let Some(quoted) = self.quoted_msat {
            write!(f, " of the {quoted} it quoted")?;
        }
        Ok(())
    }
}

/// Why, as the CLI prints it, where the wallet may have recorded no reason.
pub fn because(failure: Option<&Failure>) -> String {
    failure.map_or_else(|| "no reason was recorded".to_string(), ToString::to_string)
}

/// An event's data: the resource it is about, by path, and why where a payment failed.
#[derive(Debug, Deserialize)]
pub struct Changed {
    pub path: String,
    pub failure: Option<Failure>,
}

/// The data of an event about a resource.
pub fn changed(data: &str) -> Result<Changed, serde_json::Error> {
    serde_json::from_str(data)
}

/// An event's type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    InvoiceExpired,
    InvoicePaid,
    InvoicePaymentFailed,
    Lagged,
    /// A type this CLI does not know, from a newer daemon.
    Other,
    PaymentFailed,
    PaymentSucceeded,
}

impl From<&str> for Kind {
    fn from(kind: &str) -> Self {
        match kind {
            "invoice_expired" => Self::InvoiceExpired,
            "invoice_paid" => Self::InvoicePaid,
            "invoice_payment_failed" => Self::InvoicePaymentFailed,
            "lagged" => Self::Lagged,
            "payment_failed" => Self::PaymentFailed,
            "payment_succeeded" => Self::PaymentSucceeded,
            _ => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(funding: &str) -> Result<Channel, serde_json::Error> {
        serde_json::from_str(&format!(
            r#"{{"channel_id":"01","counterparty":"02","state":"usable","capacity_msat":"3",
            "spendable_msat":"2","receivable_msat":"1",{funding},"confirmations":null,
            "zero_conf":null,"commitments":"zero_fee"}}"#
        ))
    }

    #[test]
    fn a_channel_funded_by_an_output_reads_with_it() {
        let read = channel(r#""funding_txid":"ab","funding_vout":1"#).unwrap();
        let funding = read.funding.unwrap();
        assert_eq!((funding.txid.as_str(), funding.vout), ("ab", 1));
        assert!(
            channel(r#""funding_txid":null,"funding_vout":null"#)
                .unwrap()
                .funding
                .is_none()
        );
    }

    #[test]
    fn a_funding_txid_without_its_vout_is_refused_naming_the_channel() {
        let refused = channel(r#""funding_txid":"ab","funding_vout":null"#).unwrap_err();
        assert!(
            refused.to_string().contains("channel 01 names"),
            "{refused}"
        );
    }

    #[test]
    fn an_amount_is_a_string_of_digits_and_nothing_else() {
        let balance = |spendable: &str| {
            serde_json::from_str::<Balance>(&format!(
                r#"{{"spendable_msat":{spendable},"pending_msat":"0","uncounted":false,"synced_at":null}}"#
            ))
        };
        assert_eq!(balance(r#""7""#).unwrap().spendable_msat, Msat(7));
        assert!(balance("7").is_err());
        assert!(balance(r#""+7""#).is_err());
        assert!(balance(r#""""#).is_err());
    }

    #[test]
    fn an_absent_or_null_amount_is_unknown() {
        let payment: Payment =
            serde_json::from_str(r#"{"amount_msat":null,"state":"succeeded"}"#).unwrap();
        assert_eq!((payment.amount_msat, payment.fee_msat), (None, None));
        assert_eq!(shown(payment.fee_msat), "unknown");
    }

    #[test]
    fn a_failure_shows_its_reason_and_what_the_lsp_kept() {
        let changed = changed(
            r#"{"path":"/invoices/07","failure":{"reason":"lsp_overcharged","withheld_msat":"2000000","quoted_msat":"1000000"}}"#,
        )
        .unwrap();
        assert_eq!(
            because(changed.failure.as_ref()),
            "lsp_overcharged, the LSP withheld 2000000 msat of the 1000000 msat it quoted"
        );
    }

    #[test]
    fn an_unknown_event_type_is_other() {
        assert_eq!(Kind::from("channel_ready"), Kind::Other);
        assert_eq!(Kind::from("invoice_paid"), Kind::InvoicePaid);
    }

    #[test]
    fn a_balance_reads_when_it_synced_or_that_it_never_has() {
        let balance = |synced_at: &str| {
            serde_json::from_str::<Balance>(&format!(
                r#"{{"spendable_msat":"0","pending_msat":"0","uncounted":false,"synced_at":{synced_at}}}"#
            ))
        };
        assert_eq!(
            balance(r#""1970-01-01T00:01:40Z""#).unwrap().synced_at,
            Some(Duration::from_secs(100))
        );
        assert_eq!(balance("null").unwrap().synced_at, None);
        assert!(balance(r#""yesterday""#).is_err());
    }
}
