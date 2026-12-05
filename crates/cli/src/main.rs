//! Spec 01, Surfaces: the desktop CLI, a client of the daemon's API. It parses input, calls the
//! API and renders what comes back, and decides nothing.

mod client;
mod domain;

use std::borrow::Cow;
use std::error::Error;
use std::fmt::Display;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use client::{Client, ClientError, Events};
use domain::{
    Channel, ChannelState, Commitments, Failure, Funding, Invoice, InvoiceRequest, InvoiceState,
    Payment, PaymentRequest, PaymentState, StreamEvent,
};
use tender_api::time::rfc3339;
use tender_core::amount::Msat;
use tender_core::balance::{DEFAULT_MAX_AGE_SECS, Freshness, MaxAge, freshness};
use tender_core::fee_limit::MaxRoutingFee;
use tender_core::invoice::Paid;
use tender_core::report::causes;
use tokio::signal::unix::{Signal, SignalKind, signal};

/// How often a follower tries a daemon that stopped.
const RETRY: Duration = Duration::from_secs(1);

/// The socket's path under `XDG_RUNTIME_DIR` when no `--socket` names one, as the daemon's.
const DEFAULT_SOCKET: &str = "tender/tenderd.sock";

#[derive(Parser)]
#[command(about = "Tender: self-custodial Lightning, a client of one LSP, through tenderd")]
struct Cli {
    /// The daemon's API socket [default: `$XDG_RUNTIME_DIR/tender/tenderd.sock`]
    #[arg(long, env = "TENDER_SOCKET")]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print what the wallet can spend, and what is on its way beside it
    Balance {
        /// The most age, in seconds, of the chain view behind the balance before it is warned of
        #[arg(
            long,
            env = "TENDER_MAX_BALANCE_AGE_SECS",
            default_value_t = DEFAULT_MAX_AGE_SECS
        )]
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
        /// The most to pay in routing fees, in millisatoshis [default: the daemon's, else 1% of
        /// the amount plus 50 sat]
        #[arg(long, env = "TENDER_MAX_ROUTING_FEE_MSAT")]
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
    #[error("invoice {path} expired unpaid")]
    Expired { path: String },
    #[error("Ctrl-C while posting {request} to {path}; whatever the daemon began goes on there")]
    Interrupted { path: &'static str, request: String },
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
    #[error("payment {path} failed: {}", domain::because(.failure.as_ref()))]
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
                        "tenderd is away ({}); waiting for it to serve again",
                        causes(&error)
                    );
                    told = true;
                }
                tokio::time::sleep(RETRY).await;
            }
            answered => {
                if told {
                    eprintln!("tenderd serves again");
                }
                return answered;
            }
        }
    }
}

/// What a validated stream event means to a follower of a resource.
#[derive(Debug, Eq, PartialEq)]
enum Seen {
    /// About it, and ends nothing.
    Aside(Failure),
    /// The stream ended or broke unlagged, as it does when the daemon stops.
    Ended,
    /// About it, and may have ended it, with any failure carried on the event.
    Ending(Option<Failure>),
    /// The stream fell behind, so events about it may be gone.
    Lagged,
    Other,
}

fn seen_invoice(event: StreamEvent, path: &str) -> Seen {
    match event {
        StreamEvent::InvoiceExpired { path: event_path }
        | StreamEvent::InvoicePaid { path: event_path }
            if event_path == path =>
        {
            Seen::Ending(None)
        }
        StreamEvent::InvoicePaymentFailed {
            path: event_path,
            failure,
        } if event_path == path => Seen::Aside(failure),
        StreamEvent::Lagged => Seen::Lagged,
        StreamEvent::InvoiceExpired { .. }
        | StreamEvent::InvoicePaid { .. }
        | StreamEvent::InvoicePaymentFailed { .. }
        | StreamEvent::Other
        | StreamEvent::PaymentFailed { .. }
        | StreamEvent::PaymentSucceeded { .. } => Seen::Other,
    }
}

fn seen_payment(event: StreamEvent, path: &str) -> Seen {
    match event {
        StreamEvent::Lagged => Seen::Lagged,
        StreamEvent::PaymentFailed {
            path: event_path,
            failure,
        } if event_path == path => Seen::Ending(Some(failure)),
        StreamEvent::PaymentSucceeded { path: event_path } if event_path == path => {
            Seen::Ending(None)
        }
        StreamEvent::InvoiceExpired { .. }
        | StreamEvent::InvoicePaid { .. }
        | StreamEvent::InvoicePaymentFailed { .. }
        | StreamEvent::Other
        | StreamEvent::PaymentFailed { .. }
        | StreamEvent::PaymentSucceeded { .. } => Seen::Other,
    }
}

/// Follows a resource on `events` until a read via `read`, judged by `ended`, finishes it,
/// returning that outcome and the last ending event's failure since the stream was last taken.
async fn follow<T, End, F>(
    client: &Client,
    mut events: Events,
    classify: impl Fn(StreamEvent) -> Seen,
    mut read: impl FnMut() -> F,
    ended: impl Fn(T) -> Option<End>,
    aside: impl Fn(&Failure),
) -> Result<(End, Option<Failure>), Box<dyn Error>>
where
    F: Future<Output = Result<T, ClientError>>,
{
    let mut last = None;
    loop {
        let seen = match events.next().await {
            Err(error) if error.unavailable() => Seen::Ended,
            Err(error) => return Err(error.into()),
            Ok(None) => Seen::Ended,
            Ok(Some(event)) => classify(event),
        };
        let should_read = match seen {
            Seen::Aside(failure) => {
                aside(&failure);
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
            Seen::Ending(failure) => {
                last = failure;
                true
            }
            Seen::Other => false,
        };
        if !should_read {
            continue;
        }
        let resource = waiting_out(&mut read).await?;
        if let Some(done) = ended(resource) {
            return Ok((done, last));
        }
    }
}

enum InvoiceEnd {
    Expired,
    Paid(Paid),
}

async fn receive(client: &Client, request: &InvoiceRequest) -> Result<Paid, Box<dyn Error>> {
    let mut interrupts = interrupts();
    let cancelled = CliError::Cancelled { path: "/invoices" };
    // Subscribed before it exists, so nothing about it goes unseen.
    let events = unless_interrupted(&mut interrupts, cancelled, async {
        Ok(client.events().await?)
    })
    .await?;
    let interrupted = CliError::Interrupted {
        path: "/invoices",
        request: request.to_string(),
    };
    let path = unless_interrupted(&mut interrupts, interrupted, async {
        let made = client.create_invoice(request).await?;
        let path = made
            .location
            .ok_or(CliError::NoLocation { what: "invoice" })?;
        print("the invoice", &made.resource.bolt11)?;
        Ok(path)
    })
    .await?;
    eprintln!("waiting for the payment; Ctrl-C stops waiting");
    let stopped = CliError::Stopped { path: path.clone() };
    let (end, _) = unless_interrupted(
        &mut interrupts,
        stopped,
        follow(
            client,
            events,
            |event| seen_invoice(event, &path),
            || client.invoice(&path),
            |invoice: Invoice| match invoice.state {
                InvoiceState::Expired => Some(InvoiceEnd::Expired),
                InvoiceState::Open { .. } => None,
                InvoiceState::Paid(paid) => Some(InvoiceEnd::Paid(paid)),
            },
            |failure| {
                eprintln!("a payment was failed back, the invoice stays open: {failure}");
            },
        ),
    )
    .await?;
    match end {
        InvoiceEnd::Expired => Err(CliError::Expired { path }.into()),
        InvoiceEnd::Paid(paid) => Ok(paid),
    }
}

struct SucceededPayment {
    amount: Option<Msat>,
    fee: Option<Msat>,
}

enum PaymentEnd {
    Failed(Option<Failure>),
    Succeeded(SucceededPayment),
}

async fn pay(
    client: &Client,
    request: &PaymentRequest,
) -> Result<SucceededPayment, Box<dyn Error>> {
    let mut interrupts = interrupts();
    let cancelled = CliError::Cancelled { path: "/payments" };
    // Subscribed before it exists, so nothing about it goes unseen.
    let events = unless_interrupted(&mut interrupts, cancelled, async {
        Ok(client.events().await?)
    })
    .await?;
    let interrupted = CliError::Interrupted {
        path: "/payments",
        request: request.to_string(),
    };
    let path = unless_interrupted(&mut interrupts, interrupted, async {
        let sent = client.create_payment(request).await?;
        let path = sent
            .location
            .ok_or(CliError::NoLocation { what: "payment" })?;
        Ok(path)
    })
    .await?;
    let stopped = CliError::Stopped { path: path.clone() };
    let (end, last) = unless_interrupted(
        &mut interrupts,
        stopped,
        follow(
            client,
            events,
            |event| seen_payment(event, &path),
            || client.payment(&path),
            |payment: Payment| match payment.state {
                PaymentState::Failed { failure } => Some(PaymentEnd::Failed(failure)),
                PaymentState::Pending => None,
                PaymentState::Succeeded { fee } => Some(PaymentEnd::Succeeded(SucceededPayment {
                    amount: payment.amount,
                    fee,
                })),
            },
            |_| {},
        ),
    )
    .await?;
    match end {
        // The read can come before the wallet has recorded what the event already said.
        PaymentEnd::Failed(failure) => Err(CliError::PaymentFailed {
            path,
            failure: failure.or(last),
        }
        .into()),
        PaymentEnd::Succeeded(paid) => Ok(paid),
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

/// What `tender channels` prints: a line per channel, or one saying there are none.
fn listed(channels: &[Channel]) -> Vec<String> {
    if channels.is_empty() {
        vec!["no channels".to_string()]
    } else {
        channels.iter().map(described).collect()
    }
}

/// Prints the balance, warning of funds it leaves out and of a chain view older than `max_age`.
async fn balance(client: &Client, max_age: MaxAge) -> Result<(), Box<dyn Error>> {
    // Read first, so a clock that fails prints no balance.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(CliError::ClockBeforeEpoch)?;
    let balance = client.balance().await?;
    print(
        "the balance",
        format!(
            "{} spendable, {} pending",
            balance.spendable, balance.pending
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
            let channels = client.channels().await?;
            listed(&channels)
                .into_iter()
                .try_for_each(|line| print("the channels", line))?;
        }
        Command::Info => {
            let node = client.node().await?;
            print("the node ID", node.id())?;
        }
        Command::Pay {
            invoice,
            amount_msat,
            max_routing_fee_msat,
        } => {
            let request = PaymentRequest {
                bolt11: invoice,
                amount: amount_msat.map(Msat),
                max_routing_fee: max_routing_fee_msat.map(|fee| MaxRoutingFee(Msat(fee))),
            };
            let paid = pay(&client, &request).await?;
            print(
                "the payment sent",
                format!(
                    "paid {}, routing fee {}",
                    domain::shown(paid.amount),
                    domain::shown(paid.fee)
                ),
            )?;
        }
        Command::Receive {
            amount_msat,
            description,
            expiry_secs,
        } => {
            let request = InvoiceRequest {
                amount: Msat(amount_msat),
                description,
                expiry_secs,
            };
            let paid = receive(&client, &request).await?;
            print(
                "the payment received",
                format!(
                    "received {}, the LSP withheld {}",
                    paid.received, paid.withheld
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
    use domain::{EventError, parse_event};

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

    #[test]
    fn an_end_of_the_followed_resource_is_ending() {
        let event = parse_event("payment_succeeded", r#"{"path":"/payments/07"}"#).unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Ending(None));
    }

    #[test]
    fn an_end_of_another_resource_is_other() {
        let event = parse_event("payment_succeeded", r#"{"path":"/payments/08"}"#).unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Other);
    }

    #[test]
    fn an_event_about_it_that_ends_nothing_is_aside() {
        let event = parse_event(
            "invoice_payment_failed",
            r#"{"path":"/invoices/07","failure":{"reason":"other"}}"#,
        )
        .unwrap();
        assert!(matches!(
            seen_invoice(event, "/invoices/07"),
            Seen::Aside(_)
        ));
    }

    #[test]
    fn a_known_event_with_bad_data_is_an_error_not_skipped() {
        assert!(matches!(
            parse_event("payment_succeeded", "{}"),
            Err(EventError::Json { .. })
        ));
    }

    #[test]
    fn an_unknown_event_is_other_whatever_its_data() {
        let event = parse_event("channel_ready", "not json").unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Other);
    }

    #[test]
    fn a_lag_is_lagged() {
        let event = parse_event("lagged", r#"{"missed":3}"#).unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Lagged);
    }
}
