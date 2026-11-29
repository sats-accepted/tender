//! Spec 01, Surfaces: the desktop CLI, a client of the daemon's API. It parses input, calls the
//! API and renders what comes back, and decides nothing.

mod client;
mod wire;

use std::borrow::Cow;
use std::error::Error;
use std::fmt::Display;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use client::{Client, ClientError, Events};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::signal::unix::{Signal, SignalKind, signal};
use wallet_core::balance::{Freshness, MaxAge, freshness};
use wallet_core::report::causes;
use wallet_core::time::rfc3339;
use wire::{
    Balance, Changed, Channel, ChannelState, Channels, Commitments, Failure, Funding, Invoice,
    InvoiceState, Kind, Node, Payment, PaymentState,
};

/// How often a follower tries a daemon that stopped.
const RETRY: Duration = Duration::from_secs(1);

/// The socket's path under `XDG_RUNTIME_DIR` when no `--socket` names one, as the daemon's.
const DEFAULT_SOCKET: &str = "wallet/walletd.sock";

#[derive(Parser)]
#[command(about = "A self-custodial Lightning wallet, a client of one LSP")]
struct Cli {
    /// The daemon's API socket [default: `$XDG_RUNTIME_DIR/wallet/walletd.sock`]
    #[arg(long, env = "WALLET_SOCKET")]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print what the wallet can spend, and what is on its way beside it
    Balance {
        /// The most age, in seconds, of the chain view behind the balance before it is warned of
        #[arg(long, env = "WALLET_MAX_BALANCE_AGE_SECS", default_value_t = 300)]
        max_age_secs: u64,
    },
    /// Print the node's channels, one per line
    Channels,
    /// Print the node's ID
    Info,
    /// Pay a BOLT11 invoice, then follow the payment until it settles
    Pay {
        invoice: String,
        /// The amount, in millisatoshis, for an invoice that names none
        #[arg(long)]
        amount_msat: Option<u64>,
        /// The most to pay in routing fees, in millisatoshis [default: the daemon's]
        #[arg(long, env = "WALLET_MAX_ROUTING_FEE_MSAT")]
        max_routing_fee_msat: Option<u64>,
    },
    /// Print an invoice for an amount, then follow it until it is paid or expires
    Receive {
        /// The amount, in millisatoshis
        amount_msat: u64,
        #[arg(long, default_value = "")]
        description: String,
        /// How long the invoice stays payable, in seconds [default: the daemon's]
        #[arg(long)]
        expiry_secs: Option<u32>,
    },
}

#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error("Ctrl-C before posting to {path}; nothing was asked of the daemon")]
    Cancelled { path: &'static str },
    #[error("reading the clock to age the balance: it is before the Unix epoch")]
    ClockBeforeEpoch(#[source] SystemTimeError),
    #[error("bad data in a {kind} event: {data}")]
    EventData {
        kind: String,
        data: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("invoice {path} expired unpaid")]
    Expired { path: String },
    #[error("Ctrl-C while posting {request} to {path}; whatever the daemon began goes on there")]
    Interrupted { path: &'static str, request: Value },
    #[error("the daemon gave no Location for the {what} it made")]
    NoLocation { what: &'static str },
    #[error("no --socket is given and XDG_RUNTIME_DIR, under which it defaults, is unset")]
    NoSocket,
    #[error("printing {what}")]
    Output {
        what: String,
        #[source]
        source: io::Error,
    },
    #[error("payment {path} failed: {}", wire::because(.failure.as_ref()))]
    PaymentFailed {
        path: String,
        failure: Option<Failure>,
    },
    #[error("stopped following {path}; it goes on in the daemon")]
    Stopped { path: String },
}

fn print(what: impl Into<String>, line: impl Display) -> Result<(), CliError> {
    writeln!(io::stdout(), "{line}").map_err(|source| CliError::Output {
        what: what.into(),
        source,
    })
}

/// Ctrl-C from now on, so none between two steps is missed; without it, Ctrl-C ends the CLI
/// at once.
fn interrupts() -> Option<Signal> {
    signal(SignalKind::interrupt())
        .inspect_err(|error| eprintln!("warning: Ctrl-C ends the CLI at once: {error}"))
        .ok()
}

/// Runs `work` unless Ctrl-C comes first, which ends only the CLI's part.
async fn unless_interrupted<T>(
    interrupts: &mut Option<Signal>,
    interrupted: CliError,
    work: impl Future<Output = Result<T, Box<dyn Error>>>,
) -> Result<T, Box<dyn Error>> {
    let interrupt = async {
        if let Some(interrupts) = interrupts
            && interrupts.recv().await.is_some()
        {
            return;
        }
        // No signal can come any more, so none ever interrupts.
        std::future::pending::<()>().await;
    };
    tokio::select! {
        () = interrupt => Err(interrupted.into()),
        done = work => done,
    }
}

/// Makes `call` until the daemon answers it, waiting out a daemon that is away.
async fn waiting_out<T, F>(mut call: impl FnMut() -> F) -> Result<T, ClientError>
where
    F: Future<Output = Result<T, ClientError>>,
{
    let mut told = false;
    loop {
        match call().await {
            Err(error) if error.unavailable() => {
                if !told {
                    eprintln!(
                        "walletd is away ({}); waiting for it to serve again",
                        causes(&error)
                    );
                    told = true;
                }
                tokio::time::sleep(RETRY).await;
            }
            answered => {
                if told {
                    eprintln!("walletd serves again");
                }
                return answered;
            }
        }
    }
}

/// What an event on the stream means to a follower of the resource at `path`.
#[derive(Debug)]
enum Seen {
    /// About it, and ends nothing.
    Aside(Kind, Changed),
    /// The stream ended or broke unlagged, as it does when the daemon stops.
    Ended,
    /// About it, and may have ended it.
    Ending(Changed),
    /// The stream fell behind, so events about it may be gone.
    Lagged,
    Other,
}

fn seen(kind: &str, data: &str, path: &str, ends: &[Kind]) -> Result<Seen, CliError> {
    let known = match Kind::from(kind) {
        Kind::Lagged => return Ok(Seen::Lagged),
        Kind::Other => return Ok(Seen::Other),
        known => known,
    };
    let changed = wire::changed(data).map_err(|source| CliError::EventData {
        kind: kind.to_string(),
        data: data.to_string(),
        source,
    })?;
    Ok(if changed.path != path {
        Seen::Other
    } else if ends.contains(&known) {
        Seen::Ending(changed)
    } else {
        Seen::Aside(known, changed)
    })
}

/// Follows the resource at `path` on `events` until a read of it, as `ended` judges it, finds
/// it ended, then returns that read and the last ending event about it since the stream was
/// last taken. Each event about it that ends nothing is passed to `aside`.
async fn follow<T: DeserializeOwned>(
    client: &Client,
    mut events: Events,
    path: &str,
    ends: &[Kind],
    ended: impl Fn(&T) -> bool,
    aside: impl Fn(Kind, &Changed),
) -> Result<(T, Option<Changed>), Box<dyn Error>> {
    let mut last = None;
    loop {
        let seen = match events.next().await {
            Err(error) if error.unavailable() => Seen::Ended,
            Err(error) => return Err(error.into()),
            Ok(None) => Seen::Ended,
            Ok(Some(event)) => seen(&event.kind, &event.data, path, ends)?,
        };
        let read = match seen {
            Seen::Aside(kind, changed) => {
                aside(kind, &changed);
                false
            }
            Seen::Ended | Seen::Lagged => {
                // A stopping daemon ends each new stream at once; pausing keeps that from spinning.
                if matches!(seen, Seen::Ended) {
                    tokio::time::sleep(RETRY).await;
                }
                // Subscribed before the read, so a change between the two is not missed.
                events = waiting_out(|| client.events()).await?;
                last = None;
                true
            }
            // A send failed and tried again reads as pending, and its next event wakes this.
            Seen::Ending(changed) => {
                last = Some(changed);
                true
            }
            Seen::Other => false,
        };
        if !read {
            continue;
        }
        let resource: T = waiting_out(|| client.get(path)).await?;
        if ended(&resource) {
            return Ok((resource, last));
        }
    }
}

async fn receive(client: &Client, request: Value) -> Result<Invoice, Box<dyn Error>> {
    let mut interrupts = interrupts();
    let cancelled = CliError::Cancelled { path: "/invoices" };
    // Subscribed before it exists, so nothing about it goes unseen.
    let events = unless_interrupted(&mut interrupts, cancelled, async {
        Ok(client.events().await?)
    })
    .await?;
    let interrupted = CliError::Interrupted {
        path: "/invoices",
        request: request.clone(),
    };
    let path = unless_interrupted(&mut interrupts, interrupted, async {
        let made = client.post::<Invoice>("/invoices", &request).await?;
        let path = made
            .location
            .ok_or(CliError::NoLocation { what: "invoice" })?;
        print("the invoice", &made.resource.bolt11)?;
        Ok(path)
    })
    .await?;
    eprintln!("waiting for the payment; Ctrl-C stops waiting");
    let stopped = CliError::Stopped { path: path.clone() };
    let (invoice, _) = unless_interrupted(
        &mut interrupts,
        stopped,
        follow::<Invoice>(
            client,
            events,
            &path,
            &[Kind::InvoiceExpired, Kind::InvoicePaid],
            |invoice| invoice.state != InvoiceState::Open,
            |kind, changed| {
                if let (Kind::InvoicePaymentFailed, Some(failure)) = (kind, &changed.failure) {
                    eprintln!("a payment was failed back, the invoice stays open: {failure}");
                }
            },
        ),
    )
    .await?;
    match invoice.state {
        InvoiceState::Expired => Err(CliError::Expired { path }.into()),
        InvoiceState::Open | InvoiceState::Paid => Ok(invoice),
    }
}

async fn pay(client: &Client, request: Value) -> Result<Payment, Box<dyn Error>> {
    let mut interrupts = interrupts();
    let cancelled = CliError::Cancelled { path: "/payments" };
    // Subscribed before it exists, so nothing about it goes unseen.
    let events = unless_interrupted(&mut interrupts, cancelled, async {
        Ok(client.events().await?)
    })
    .await?;
    let interrupted = CliError::Interrupted {
        path: "/payments",
        request: request.clone(),
    };
    let path = unless_interrupted(&mut interrupts, interrupted, async {
        let sent = client.post::<Payment>("/payments", &request).await?;
        let path = sent
            .location
            .ok_or(CliError::NoLocation { what: "payment" })?;
        Ok(path)
    })
    .await?;
    let stopped = CliError::Stopped { path: path.clone() };
    let (payment, last) = unless_interrupted(
        &mut interrupts,
        stopped,
        follow::<Payment>(
            client,
            events,
            &path,
            &[Kind::PaymentFailed, Kind::PaymentSucceeded],
            |payment| payment.state != PaymentState::Pending,
            |_, _| {},
        ),
    )
    .await?;
    match payment.state {
        // The read can come before the wallet has recorded what the event already said.
        PaymentState::Failed => Err(CliError::PaymentFailed {
            path,
            failure: payment.failure.or(last.and_then(|changed| changed.failure)),
        }
        .into()),
        PaymentState::Pending | PaymentState::Succeeded => Ok(payment),
    }
}

/// One line for `channel`: its ID, peer, state, amounts, funding and type.
fn described(channel: &Channel) -> String {
    let state = match channel.state {
        ChannelState::Closing => "closing",
        ChannelState::Offline => "offline",
        ChannelState::Opening => "opening",
        ChannelState::Usable => "usable",
    };
    let funding = channel.funding.as_ref().map_or_else(
        || "no funding yet".to_string(),
        |Funding {
             txid,
             vout,
             confirmations,
         }| {
            let depth: Cow<str> = match confirmations {
                Some(0) => "unconfirmed".into(),
                Some(1) => "1 confirmation".into(),
                Some(confirmations) => format!("{confirmations} confirmations").into(),
                None => "confirmations unknown".into(),
            };
            format!("funding {txid}:{vout} {depth}")
        },
    );
    let zero_conf = match channel.zero_conf {
        Some(true) => "zero-conf",
        Some(false) => "needs confirmations",
        None => "zero-conf unknown",
    };
    let commitments = match channel.commitments {
        Some(Commitments::Anchors) => "anchor commitments",
        Some(Commitments::Other) => "other commitments",
        Some(Commitments::ZeroFee) => "zero-fee commitments",
        None => "commitments unknown",
    };
    format!(
        "{} with {}: {state}, {} capacity, {} spendable, {} receivable, {funding}, {zero_conf}, \
         {commitments}",
        channel.id, channel.counterparty, channel.capacity, channel.spendable, channel.receivable
    )
}

/// What `wallet channels` prints: a line per channel, or one saying there are none.
fn listed(channels: &[Channel]) -> Vec<String> {
    if channels.is_empty() {
        vec!["no channels".to_string()]
    } else {
        channels.iter().map(described).collect()
    }
}

/// Prints the balance, warning of funds it leaves out and of a chain view older than `max_age`.
async fn balance(client: &Client, max_age: MaxAge) -> Result<(), Box<dyn Error>> {
    // Read first, so a clock that fails prints no balance; whole seconds, as LDK Node times syncs.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|now| Duration::from_secs(now.as_secs()))
        .map_err(CliError::ClockBeforeEpoch)?;
    let balance: Balance = client.get("/balance").await?;
    print(
        "the balance",
        format!(
            "{} spendable, {} pending",
            balance.spendable_msat, balance.pending_msat
        ),
    )?;
    if balance.uncounted {
        eprintln!("warning: funds from a closed channel or on chain are not in this balance");
    }
    match freshness(now, balance.synced_at, max_age) {
        Freshness::Current => {}
        Freshness::Stale { synced_at, age } => eprintln!(
            "warning: the balance is as of {}, {} s ago; a close or a confirmation since is \
             not in it",
            rfc3339(synced_at),
            age.as_secs()
        ),
        Freshness::Unsynced => eprintln!(
            "warning: the node's wallets have not both synced with the chain yet; a close or a \
             confirmation may not be in this balance"
        ),
    }
    Ok(())
}

async fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
    let socket = match cli.socket {
        None => std::env::var_os("XDG_RUNTIME_DIR")
            .map(|dir| PathBuf::from(dir).join(DEFAULT_SOCKET))
            .ok_or(CliError::NoSocket)?,
        Some(socket) => socket,
    };
    let client = Client::new(socket);
    match cli.command {
        Command::Balance { max_age_secs } => {
            balance(&client, MaxAge(Duration::from_secs(max_age_secs))).await?;
        }
        Command::Channels => {
            let Channels { channels } = client.get("/channels").await?;
            listed(&channels)
                .into_iter()
                .try_for_each(|line| print("the channels", line))?;
        }
        Command::Info => {
            let node: Node = client.get("/node").await?;
            print("the node ID", node.id)?;
        }
        Command::Pay {
            invoice,
            amount_msat,
            max_routing_fee_msat,
        } => {
            let mut request = json!({"bolt11": invoice});
            if let Some(amount) = amount_msat {
                request["amount_msat"] = amount.to_string().into();
            }
            if let Some(fee) = max_routing_fee_msat {
                request["max_routing_fee_msat"] = fee.to_string().into();
            }
            let paid = pay(&client, request).await?;
            print(
                "the payment sent",
                format!(
                    "paid {}, routing fee {}",
                    wire::shown(paid.amount_msat),
                    wire::shown(paid.fee_msat)
                ),
            )?;
        }
        Command::Receive {
            amount_msat,
            description,
            expiry_secs,
        } => {
            let mut request = json!({
                "amount_msat": amount_msat.to_string(),
                "description": description,
            });
            if let Some(expiry) = expiry_secs {
                request["expiry_secs"] = expiry.into();
            }
            let received = receive(&client, request).await?;
            print(
                "the payment received",
                format!(
                    "received {}, the LSP withheld {}",
                    wire::shown(received.received_msat),
                    wire::shown(received.withheld_msat)
                ),
            )?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Err(error) => {
            eprintln!("error: starting a runtime: {error}");
            return ExitCode::FAILURE;
        }
        Ok(runtime) => runtime,
    };
    match runtime.block_on(run(cli)) {
        Err(error) => {
            eprintln!("error: {}", causes(&*error));
            ExitCode::FAILURE
        }
        Ok(()) => ExitCode::SUCCESS,
    }
}

#[cfg(test)]
mod tests {
    use wallet_core::amount::Msat;

    use super::*;

    fn usable() -> Channel {
        Channel {
            id: "01".repeat(32),
            counterparty: "02".repeat(33),
            state: ChannelState::Usable,
            capacity: Msat(74_800_000),
            spendable: Msat(68_000_000),
            receivable: Msat(5_800_000),
            funding: Some(Funding {
                txid: "ab".repeat(32),
                vout: 1,
                confirmations: Some(0),
            }),
            zero_conf: Some(true),
            commitments: Some(Commitments::ZeroFee),
        }
    }

    #[test]
    fn a_channel_is_one_line_of_its_details() {
        assert_eq!(
            listed(&[usable()]),
            [format!(
                "{} with {}: usable, 74800000 msat capacity, 68000000 msat spendable, 5800000 \
                 msat receivable, funding {}:1 unconfirmed, zero-conf, zero-fee commitments",
                "01".repeat(32),
                "02".repeat(33),
                "ab".repeat(32)
            )]
        );
    }

    #[test]
    fn a_wallet_with_no_channel_says_so() {
        assert_eq!(listed(&[]), ["no channels"]);
    }

    #[test]
    fn what_the_daemon_does_not_know_yet_is_said() {
        let opening = Channel {
            state: ChannelState::Opening,
            funding: None,
            zero_conf: None,
            commitments: None,
            ..usable()
        };
        let line = described(&opening);
        assert!(
            line.ends_with(
                "opening, 74800000 msat capacity, 68000000 msat spendable, 5800000 msat \
                 receivable, no funding yet, zero-conf unknown, commitments unknown"
            ),
            "{line}"
        );
    }

    #[test]
    fn a_funding_says_how_deep_it_is() {
        let at = |confirmations| {
            described(&Channel {
                funding: Some(Funding {
                    txid: "ab".repeat(32),
                    vout: 1,
                    confirmations,
                }),
                ..usable()
            })
        };
        assert!(at(Some(1)).contains(":1 1 confirmation,"));
        assert!(at(Some(6)).contains(":1 6 confirmations,"));
        assert!(at(None).contains(":1 confirmations unknown,"));
    }

    const ENDS: &[Kind] = &[Kind::PaymentFailed, Kind::PaymentSucceeded];

    fn seen_on(kind: &str, data: &str) -> Seen {
        seen(kind, data, "/payments/07", ENDS).unwrap()
    }

    #[test]
    fn an_end_of_the_followed_resource_is_ending() {
        assert!(matches!(
            seen_on("payment_succeeded", r#"{"path":"/payments/07"}"#),
            Seen::Ending(_)
        ));
    }

    #[test]
    fn an_end_of_another_resource_is_other() {
        assert!(matches!(
            seen_on("payment_succeeded", r#"{"path":"/payments/08"}"#),
            Seen::Other
        ));
    }

    #[test]
    fn an_event_about_it_that_ends_nothing_is_aside() {
        assert!(matches!(
            seen_on("invoice_payment_failed", r#"{"path":"/payments/07"}"#),
            Seen::Aside(Kind::InvoicePaymentFailed, _)
        ));
    }

    #[test]
    fn a_known_event_with_bad_data_is_an_error_not_skipped() {
        assert!(matches!(
            seen("payment_succeeded", "{}", "/payments/07", ENDS),
            Err(CliError::EventData { .. })
        ));
    }

    #[test]
    fn an_unknown_event_is_other_whatever_its_data() {
        assert!(matches!(seen_on("channel_ready", "not json"), Seen::Other));
    }

    #[test]
    fn a_lag_is_lagged_whatever_its_data() {
        assert!(matches!(seen_on("lagged", r#"{"missed":3}"#), Seen::Lagged));
    }
}
