//! Spec 01, Surfaces: the desktop CLI, a client of the daemon's API. It parses input, calls the
//! API and renders what comes back, and decides nothing.

mod client;
mod domain;

use std::borrow::Cow;
use std::convert::Infallible;
use std::error::Error;
use std::fmt::Display;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use client::{Answer, Client, ClientError, EarlierSend, Events};
use domain::{
    Channel, ChannelState, Commitments, Failure, Funding, Invoice, InvoiceRequest, InvoiceState,
    Payment, PaymentHash, PaymentRequest, PaymentState, StreamEvent,
};
use tender_api::default_socket;
use tender_api::time::rfc3339;
use tender_core::amount::Msat;
use tender_core::balance::{
    DEFAULT_MAX_AGE_SECS, Freshness, MaxAge, PendingPart, SignedSplice, freshness,
};
use tender_core::closing::Unlocks;
use tender_core::fee_limit::MaxRoutingFee;
use tender_core::invoice::Paid;
use tender_core::network::Network;
use tender_core::report::causes;
use tender_web::admit::Port;
use tender_web::bridge::{self, Options, Terminal};
use tokio::signal::unix::{Signal, SignalKind, signal};

/// How often a follower tries a daemon that stopped.
const RETRY: Duration = Duration::from_secs(1);

/// The daemon's socket: `socket` if given, else `network`'s default under `runtime_dir`, the
/// value of `XDG_RUNTIME_DIR`.
fn socket_path(
    socket: Option<PathBuf>,
    network: Option<Network>,
    runtime_dir: Option<PathBuf>,
) -> Result<PathBuf, CliError> {
    match (socket, network, runtime_dir) {
        (Some(socket), _, _) => Ok(socket),
        (None, None, _) => Err(CliError::NoNetwork),
        (None, Some(_), None) => Err(CliError::NoSocket),
        (None, Some(network), Some(dir)) => Ok(dir.join(default_socket(network))),
    }
}

#[derive(Parser)]
#[command(about = "Tender: self-custodial Lightning, a client of one LSP, through tenderd")]
struct Cli {
    /// The daemon's API socket [default: `$XDG_RUNTIME_DIR/tender/<network>/tenderd.sock`]
    #[arg(long, env = "TENDER_SOCKET")]
    socket: Option<PathBuf>,
    /// The network of the daemon's wallet, regtest or signet, for the socket's default
    #[arg(long, env = "TENDER_NETWORK")]
    network: Option<Network>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print a new on-chain address
    Address,
    /// Print what the wallet can spend, and what is pending beside it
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
        /// The invoice as scanned or pasted: bare, behind `lightning:`, or in a BIP 321
        /// `bitcoin:` URI, in lowercase or uppercase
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
    /// Serve a web page of the wallet on 127.0.0.1, printing a link to open it
    ///
    /// It serves until SIGINT or SIGTERM. Each link opens one session, once, within 60 s;
    /// Enter prints a new one. Run it in the foreground, or with stdin from /dev/null: in the
    /// background of an interactive shell it stops on its first read of the terminal.
    Web {
        /// The port to listen on; 0 lets the system pick one, and 80 is refused
        #[arg(long, default_value = "0")]
        port: Port,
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
    #[error("no --socket is given, nor the --network whose socket it defaults to")]
    NoNetwork,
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
    #[error(
        "the text pays payment {pays} and also names payment {sent}, which the wallet already \
         sent to at {path}; nothing was sent"
    )]
    SentToAnother {
        pays: PaymentHash,
        sent: PaymentHash,
        path: String,
        #[source]
        refusal: Box<ClientError>,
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

/// SIGINT or SIGTERM, listened for from now on; one that cannot be listened for keeps its
/// default, which ends the CLI at once.
fn stops() -> impl Future<Output = ()> {
    let listen = |kind, name: &'static str| {
        signal(kind)
            .inspect_err(|error| eprintln!("warning: {name} ends tender web at once: {error}"))
            .ok()
    };
    let next = |signal: Option<Signal>| async move {
        if let Some(mut signal) = signal
            && signal.recv().await.is_some()
        {
            return;
        }
        std::future::pending::<()>().await;
    };
    let (interrupt, terminate) = (
        next(listen(SignalKind::interrupt(), "SIGINT")),
        next(listen(SignalKind::terminate(), "SIGTERM")),
    );
    async move {
        tokio::select! {
            () = interrupt => {}
            () = terminate => {}
        }
    }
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
enum Seen<A, End> {
    /// About it, and ends nothing.
    Aside(A),
    /// About it, and may have ended it.
    Ending,
    /// About it, and ends it as this unless a read finds another end.
    Final(End),
    /// The stream fell behind, so events about it may be gone.
    Lagged,
    Other,
}

fn seen_invoice(event: StreamEvent, path: &str) -> Seen<Failure, InvoiceEnd> {
    match event {
        StreamEvent::InvoiceExpired { path: event_path } if event_path == path => {
            Seen::Final(InvoiceEnd::Expired)
        }
        StreamEvent::InvoicePaid { path: event_path } if event_path == path => Seen::Ending,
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

fn seen_payment(event: StreamEvent, path: &str) -> Seen<Infallible, PaymentEnd> {
    match event {
        StreamEvent::Lagged => Seen::Lagged,
        StreamEvent::PaymentFailed {
            path: event_path, ..
        }
        | StreamEvent::PaymentSucceeded { path: event_path }
            if event_path == path =>
        {
            Seen::Ending
        }
        StreamEvent::InvoiceExpired { .. }
        | StreamEvent::InvoicePaid { .. }
        | StreamEvent::InvoicePaymentFailed { .. }
        | StreamEvent::Other
        | StreamEvent::PaymentFailed { .. }
        | StreamEvent::PaymentSucceeded { .. } => Seen::Other,
    }
}

/// What a follower got from the event stream.
#[derive(Debug, Eq, PartialEq)]
enum Received<A, End> {
    /// The stream ended or broke unlagged, as it does when the daemon stops.
    Ended,
    Seen(Seen<A, End>),
}

/// What `next` from the stream is to a follower reading with `classify`; a daemon away is `Ended`.
fn received<A, End>(
    next: Result<Option<StreamEvent>, ClientError>,
    classify: impl Fn(StreamEvent) -> Seen<A, End>,
) -> Result<Received<A, End>, ClientError> {
    match next {
        Err(error) if error.unavailable() => Ok(Received::Ended),
        Err(error) => Err(error),
        Ok(None) => Ok(Received::Ended),
        Ok(Some(event)) => Ok(Received::Seen(classify(event))),
    }
}

/// What a follower does next.
#[derive(Debug, Eq, PartialEq)]
enum Step<A, End> {
    /// Pass it to the caller, then read the stream on.
    Aside(A),
    /// Read the resource again, which ends as this unless the read finds another end.
    Final(End),
    /// Read the resource again.
    Read,
    /// Subscribe again, once `after` has passed if it is given, then read the resource.
    Resubscribe { after: Option<Duration> },
    /// Read the stream on.
    Wait,
}

fn step<A, End>(received: Received<A, End>) -> Step<A, End> {
    match received {
        // A stopping daemon ends each new stream at once; pausing keeps that from spinning.
        Received::Ended => Step::Resubscribe { after: Some(RETRY) },
        Received::Seen(Seen::Aside(found)) => Step::Aside(found),
        // A send failed and tried again reads as pending, and its next event wakes the follower.
        Received::Seen(Seen::Ending) => Step::Read,
        Received::Seen(Seen::Final(end)) => Step::Final(end),
        Received::Seen(Seen::Lagged) => Step::Resubscribe { after: None },
        Received::Seen(Seen::Other) => Step::Wait,
    }
}

/// The daemon's events as a follower takes them.
trait Stream {
    async fn next(&mut self) -> Result<Option<StreamEvent>, ClientError>;
    /// Subscribes again, waiting out a daemon that is away.
    async fn resubscribe(&mut self) -> Result<(), ClientError>;
}

struct Subscribed<'a> {
    client: &'a Client,
    events: Events,
}

impl Stream for Subscribed<'_> {
    async fn next(&mut self) -> Result<Option<StreamEvent>, ClientError> {
        self.events.next().await
    }

    async fn resubscribe(&mut self) -> Result<(), ClientError> {
        self.events = waiting_out(|| self.client.events()).await?;
        Ok(())
    }
}

/// Follows a resource on `events` until a read via `read`, judged by `ended`, finishes it or
/// an event names its end, returning that outcome; a read's outcome wins over the event's.
async fn follow<A, T, End, F>(
    mut events: impl Stream,
    classify: impl Fn(StreamEvent) -> Seen<A, End>,
    mut read: impl FnMut() -> F,
    ended: impl Fn(T) -> Option<End>,
    mut aside: impl FnMut(A),
) -> Result<End, Box<dyn Error>>
where
    F: Future<Output = Result<T, ClientError>>,
{
    loop {
        let named = match step(received(events.next().await, &classify)?) {
            Step::Aside(found) => {
                aside(found);
                continue;
            }
            Step::Final(end) => Some(end),
            Step::Read => None,
            Step::Resubscribe { after } => {
                if let Some(pause) = after {
                    tokio::time::sleep(pause).await;
                }
                // Subscribed before the read, so a change between the two is not missed.
                events.resubscribe().await?;
                None
            }
            Step::Wait => continue,
        };
        let resource = waiting_out(&mut read).await?;
        if let Some(done) = ended(resource).or(named) {
            return Ok(done);
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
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
        print(
            "the LSP's fee",
            format!(
                "the LSP withholds at most {} from its payment",
                made.resource.lsp_fee
            ),
        )?;
        Ok(path)
    })
    .await?;
    eprintln!("waiting for the payment; Ctrl-C stops waiting");
    let stopped = CliError::Stopped { path: path.clone() };
    let end = unless_interrupted(
        &mut interrupts,
        stopped,
        follow(
            Subscribed { client, events },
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

#[derive(Debug, Eq, PartialEq)]
struct SucceededPayment {
    amount: Option<Msat>,
    fee: Option<Msat>,
}

#[derive(Debug, Eq, PartialEq)]
enum PaymentEnd {
    Failed(Option<Failure>),
    Succeeded(SucceededPayment),
}

/// How `payment` ended, or `None` while it is pending.
fn payment_end(payment: Payment) -> Option<PaymentEnd> {
    match payment.state {
        PaymentState::Failed { failure } => Some(PaymentEnd::Failed(failure)),
        PaymentState::Pending => None,
        PaymentState::Succeeded { fee } => Some(PaymentEnd::Succeeded(SucceededPayment {
            amount: payment.amount,
            fee,
        })),
    }
}

/// The send a `POST /payments` leaves `pay` to follow.
#[derive(Debug, Eq, PartialEq)]
enum Posted {
    /// One the wallet made before, at this path.
    Earlier(String),
    /// The one this request made, at this path.
    New(String),
}

/// The send to follow after `answer` to a `POST /payments`, or why there is none.
fn posted(answer: Result<Answer<Payment>, ClientError>) -> Result<Posted, Box<dyn Error>> {
    match answer {
        Err(error) => match error.earlier_send()? {
            EarlierSend::Exists(path) => Ok(Posted::Earlier(path)),
            EarlierSend::Other {
                pays,
                sent,
                path,
                refusal,
            } => Err(CliError::SentToAnother {
                pays,
                sent,
                path,
                refusal: Box::new(refusal),
            }
            .into()),
        },
        Ok(sent) => sent
            .location
            .map(Posted::New)
            .ok_or_else(|| CliError::NoLocation { what: "payment" }.into()),
    }
}

fn paid(path: String, end: PaymentEnd) -> Result<SucceededPayment, Box<dyn Error>> {
    match end {
        PaymentEnd::Failed(failure) => Err(CliError::PaymentFailed { path, failure }.into()),
        PaymentEnd::Succeeded(paid) => Ok(paid),
    }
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
    let posted = unless_interrupted(&mut interrupts, interrupted, async {
        posted(client.create_payment(request).await)
    })
    .await?;
    let path = match posted {
        Posted::Earlier(path) => {
            eprintln!("a send to this invoice already exists at {path}");
            // Events are not replayed, so a send that already ended is learnt only by reading it.
            let stopped = CliError::Stopped { path: path.clone() };
            let payment = unless_interrupted(&mut interrupts, stopped, async {
                Ok(waiting_out(|| client.payment(&path)).await?)
            })
            .await?;
            if let Some(end) = payment_end(payment) {
                return paid(path, end);
            }
            eprintln!("waiting for the send at {path} to settle; Ctrl-C stops waiting");
            path
        }
        Posted::New(path) => path,
    };
    let stopped = CliError::Stopped { path: path.clone() };
    let end = unless_interrupted(
        &mut interrupts,
        stopped,
        follow(
            Subscribed { client, events },
            |event| seen_payment(event, &path),
            || client.payment(&path),
            payment_end,
            |never| match never {},
        ),
    )
    .await?;
    paid(path, end)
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

fn described_pending(part: &PendingPart<String>) -> String {
    match part {
        PendingPart::BelowDust {
            amount,
            added,
            limit,
        } => format!("{amount} below_dust (would add {added}, limit {limit})"),
        PendingPart::BelowFee { amount, rate } => format!("{amount} below_fee ({rate})"),
        PendingPart::Closing {
            amount,
            channel,
            unlocks,
        } => match unlocks {
            Unlocks::AtHeight(height) => {
                format!("{amount} closing (channel {channel}, unlocks at block {height})")
            }
            Unlocks::Released => format!("{amount} closing (channel {channel}, released)"),
        },
        PendingPart::FeeOverLimit {
            amount,
            estimate,
            limit,
        } => format!("{amount} fee_over_limit (estimate {estimate}, limit {limit})"),
        PendingPart::FeeOverShare {
            amount,
            fee,
            max_share,
        } => format!("{amount} fee_over_share (fee {fee}, max {max_share})"),
        PendingPart::IncomingPayment { amount } => format!("{amount} incoming_payment"),
        PendingPart::NoChannel { amount } => format!("{amount} no_channel"),
        PendingPart::Outgoing {
            amount,
            payment_hash,
            timeout_height,
        } => format!(
            "{amount} outgoing (payment {payment_hash}, can time out after block {timeout_height})"
        ),
        PendingPart::Splicing { amount, signed } => match signed {
            None => format!("{amount} splicing (negotiating)"),
            Some(SignedSplice {
                txid,
                confirmations,
            }) => {
                let depth: Cow<str> = match confirmations {
                    0 => "unconfirmed".into(),
                    1 => "1 confirmation".into(),
                    n => format!("{n} confirmations").into(),
                };
                format!("{amount} splicing ({txid}, {depth})")
            }
        },
        PendingPart::Unconfirmed { amount, txid } => format!("{amount} unconfirmed ({txid})"),
        PendingPart::Waiting { amount } => format!("{amount} waiting"),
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
    for part in &balance.pending_parts {
        print(
            "a pending balance part",
            format!("  {}", described_pending(part)),
        )?;
    }
    if balance.uncounted {
        eprintln!(
            "warning: some funds of a closing or closed channel, a send in flight that is not \
             known to be pending, an unrecorded splice-in, or unaccounted locked coins may not \
             be in this balance"
        );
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
    let socket = socket_path(
        cli.socket,
        cli.network,
        std::env::var_os("XDG_RUNTIME_DIR").map(Into::into),
    )?;
    let client = Client::new(socket.clone());
    match cli.command {
        Command::Address => {
            let address = client.create_address().await?;
            print("the address", address)?;
        }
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
        Command::Web { port } => {
            let options = Options {
                port,
                socket,
                assets: tender_web::ASSETS,
            };
            let terminal = Terminal {
                stdin: io::BufReader::new(io::stdin()),
                stdout: io::stdout(),
                stderr: io::stderr(),
            };
            bridge::serve(options, terminal, stops()).await?;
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
    use client::conflict;
    use domain::{EventError, parse_event};
    use serde_json::{Value, json};

    use super::*;

    const AT: &str = "/payments/09090909090909090909090909090909090909090909090909090909090909c9";

    fn refused(kind: &str, fields: &Value, location: Option<&str>) -> Box<dyn Error> {
        posted(Err(conflict(kind, fields, location))).unwrap_err()
    }

    #[test]
    fn a_post_answered_with_a_send_to_the_invoice_follows_that_send() {
        let found = posted(Err(conflict(
            "/problems/payment-exists",
            &Value::Null,
            Some(AT),
        )));
        assert_eq!(found.ok(), Some(Posted::Earlier(AT.to_string())));
        let found = refused("/problems/payment-exists", &Value::Null, None);
        assert!(
            matches!(
                found.downcast_ref(),
                Some(ClientError::InvalidProblem { .. })
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_post_answered_with_a_send_to_another_invoice_is_refused_naming_both() {
        let (pays, sent) = ("07".repeat(32), "09".repeat(31) + "c9");
        let found = refused(
            "/problems/other-invoice-sent",
            &json!({ "payment_hash": pays, "sent_payment_hash": sent }),
            Some(AT),
        );
        let Some(CliError::SentToAnother {
            pays: found_pays,
            sent: found_sent,
            path,
            refusal,
        }) = found.downcast_ref()
        else {
            panic!("{found:?}");
        };
        assert_eq!(
            (
                found_pays.to_string(),
                found_sent.to_string(),
                path.as_str()
            ),
            (pays, sent, AT)
        );
        assert!(
            matches!(**refusal, ClientError::Answered { .. }),
            "{refusal:?}"
        );
        let found = refused("/problems/other-invoice-sent", &Value::Null, Some(AT));
        assert!(
            matches!(
                found.downcast_ref(),
                Some(ClientError::InvalidProblem { .. })
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_post_answered_with_another_problem_is_that_problem() {
        let found = refused("/problems/id-reused", &Value::Null, Some(AT));
        assert!(
            matches!(
                found.downcast_ref(),
                Some(ClientError::Answered {
                    status: hyper::StatusCode::CONFLICT,
                    ..
                })
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_post_that_made_a_send_follows_it_at_its_location() {
        let made = |location: Option<&str>| {
            posted(Ok(Answer {
                location: location.map(str::to_string),
                resource: Payment {
                    amount: None,
                    state: PaymentState::Pending,
                },
            }))
        };
        assert_eq!(made(Some(AT)).ok(), Some(Posted::New(AT.to_string())));
        let found = made(None).unwrap_err();
        assert!(
            matches!(
                found.downcast_ref(),
                Some(CliError::NoLocation { what: "payment" })
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_send_read_pending_is_followed_and_one_that_ended_is_pays_ending() {
        let read = |state| Payment {
            amount: Some(Msat(1_000_000)),
            state,
        };
        assert_eq!(payment_end(read(PaymentState::Pending)), None);
        assert_eq!(
            payment_end(read(PaymentState::Succeeded {
                fee: Some(Msat(1_000))
            })),
            Some(PaymentEnd::Succeeded(SucceededPayment {
                amount: Some(Msat(1_000_000)),
                fee: Some(Msat(1_000)),
            }))
        );
        assert_eq!(
            payment_end(read(PaymentState::Failed { failure: None })),
            Some(PaymentEnd::Failed(None))
        );
        let ended = paid(AT.to_string(), PaymentEnd::Failed(None)).unwrap_err();
        assert!(
            matches!(
                ended.downcast_ref(),
                Some(CliError::PaymentFailed { path, failure: None }) if path == AT
            ),
            "{ended:?}"
        );
    }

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
    #[expect(clippy::too_many_lines, reason = "one case per kind of part")]
    fn every_pending_part_renders_its_amount_reason_and_fields() {
        use tender_core::fee_rate::{MaxOnchainFeeRate, SatPerVb};
        use tender_core::splice_in::MaxSpliceInFeeShare;

        assert_eq!(
            described_pending(&PendingPart::BelowDust {
                amount: Msat(766_000),
                added: Msat(545_000),
                limit: Msat(546_000),
            }),
            "766000 msat below_dust (would add 545000 msat, limit 546000 msat)"
        );
        assert_eq!(
            described_pending(&PendingPart::BelowFee {
                amount: Msat(69_000),
                rate: SatPerVb::new(2).unwrap(),
            }),
            "69000 msat below_fee (2 sat/vB)"
        );
        let closing = |unlocks| PendingPart::Closing {
            amount: Msat(40_000_000),
            channel: "cc".to_string(),
            unlocks,
        };
        assert_eq!(
            described_pending(&closing(Unlocks::AtHeight(144))),
            "40000000 msat closing (channel cc, unlocks at block 144)"
        );
        assert_eq!(
            described_pending(&closing(Unlocks::Released)),
            "40000000 msat closing (channel cc, released)"
        );
        assert_eq!(
            described_pending(&PendingPart::FeeOverLimit {
                amount: Msat(100_000_000),
                estimate: SatPerVb::new(26).unwrap(),
                limit: MaxOnchainFeeRate::default(),
            }),
            "100000000 msat fee_over_limit (estimate 26 sat/vB, limit 25 sat/vB)"
        );
        assert_eq!(
            described_pending(&PendingPart::FeeOverShare {
                amount: Msat(1_449_000),
                fee: Msat(435_000),
                max_share: MaxSpliceInFeeShare::default(),
            }),
            "1449000 msat fee_over_share (fee 435000 msat, max 30%)"
        );
        assert_eq!(
            described_pending(&PendingPart::IncomingPayment {
                amount: Msat(5_000),
            }),
            "5000 msat incoming_payment"
        );
        assert_eq!(
            described_pending(&PendingPart::NoChannel {
                amount: Msat(50_000_000),
            }),
            "50000000 msat no_channel"
        );
        assert_eq!(
            described_pending(&PendingPart::Outgoing {
                amount: Msat(1_001_000),
                payment_hash: "ee".to_string(),
                timeout_height: 344,
            }),
            "1001000 msat outgoing (payment ee, can time out after block 344)"
        );
        assert_eq!(
            described_pending(&PendingPart::Splicing {
                amount: Msat(49_565_000),
                signed: None,
            }),
            "49565000 msat splicing (negotiating)"
        );
        assert_eq!(
            described_pending(&PendingPart::Splicing {
                amount: Msat(49_565_000),
                signed: Some(SignedSplice {
                    txid: "aa".to_string(),
                    confirmations: 0,
                }),
            }),
            "49565000 msat splicing (aa, unconfirmed)"
        );
        assert_eq!(
            described_pending(&PendingPart::Splicing {
                amount: Msat(49_565_000),
                signed: Some(SignedSplice {
                    txid: "aa".to_string(),
                    confirmations: 1,
                }),
            }),
            "49565000 msat splicing (aa, 1 confirmation)"
        );
        assert_eq!(
            described_pending(&PendingPart::Unconfirmed {
                amount: Msat(50_000_000),
                txid: "bb".to_string(),
            }),
            "50000000 msat unconfirmed (bb)"
        );
        assert_eq!(
            described_pending(&PendingPart::Waiting {
                amount: Msat(20_000_000),
            }),
            "20000000 msat waiting"
        );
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
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Ending);
    }

    #[test]
    fn a_failure_of_the_followed_send_is_ending() {
        let event = parse_event(
            "payment_failed",
            r#"{"path":"/payments/07","failure":{"reason":"route_not_found"}}"#,
        )
        .unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Ending);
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
    fn a_named_socket_wins_over_the_networks_default() {
        let socket = socket_path(
            Some("/tmp/w.sock".into()),
            Some(Network::Signet),
            Some("/run/user/1000".into()),
        );
        assert_eq!(socket.unwrap(), PathBuf::from("/tmp/w.sock"));
    }

    #[test]
    fn the_socket_defaults_under_the_runtime_dir_in_the_networks_directory() {
        for (network, path) in [
            (
                Network::Regtest,
                "/run/user/1000/tender/regtest/tenderd.sock",
            ),
            (Network::Signet, "/run/user/1000/tender/signet/tenderd.sock"),
        ] {
            let socket = socket_path(None, Some(network), Some("/run/user/1000".into()));
            assert_eq!(socket.unwrap(), PathBuf::from(path));
        }
    }

    #[test]
    fn no_socket_and_no_network_is_refused() {
        assert!(matches!(
            socket_path(None, None, Some("/run/user/1000".into())),
            Err(CliError::NoNetwork)
        ));
    }

    #[test]
    fn no_socket_and_no_runtime_dir_is_refused() {
        assert!(matches!(
            socket_path(None, Some(Network::Regtest), None),
            Err(CliError::NoSocket)
        ));
    }

    #[test]
    fn a_lag_is_lagged() {
        let event = parse_event("lagged", r#"{"missed":3}"#).unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Lagged);
    }

    fn connect(kind: io::ErrorKind) -> ClientError {
        ClientError::Connect {
            socket: "/run/tenderd.sock".to_string(),
            source: kind.into(),
        }
    }

    fn payment(next: Result<Option<StreamEvent>, ClientError>) -> Received<Infallible, PaymentEnd> {
        received(next, |event| seen_payment(event, "/payments/07")).unwrap()
    }

    #[test]
    fn a_stream_that_ends_or_a_daemon_away_is_ended() {
        assert_eq!(payment(Ok(None)), Received::Ended);
        assert_eq!(
            payment(Err(connect(io::ErrorKind::ConnectionRefused))),
            Received::Ended
        );
    }

    #[test]
    fn a_stream_error_with_the_daemon_there_is_returned_as_it_is() {
        let refused = received(Err(connect(io::ErrorKind::PermissionDenied)), |event| {
            seen_payment(event, "/payments/07")
        });
        let Err(ClientError::Connect { source, .. }) = refused else {
            panic!("not the connect error: {refused:?}");
        };
        assert_eq!(source.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn an_event_is_seen_as_the_follower_reads_it() {
        let event = parse_event("payment_succeeded", r#"{"path":"/payments/07"}"#).unwrap();
        assert_eq!(payment(Ok(Some(event))), Received::Seen(Seen::Ending));
    }

    #[test]
    fn an_ended_stream_resubscribes_after_a_pause_and_a_lag_at_once() {
        assert_eq!(
            step::<Infallible, PaymentEnd>(Received::Ended),
            Step::Resubscribe { after: Some(RETRY) }
        );
        assert_eq!(
            step::<Infallible, PaymentEnd>(Received::Seen(Seen::Lagged)),
            Step::Resubscribe { after: None }
        );
    }

    #[test]
    fn an_event_that_may_end_it_reads_it_at_once_and_another_waits() {
        assert_eq!(
            step::<Infallible, PaymentEnd>(Received::Seen(Seen::Ending)),
            Step::Read
        );
        assert_eq!(
            step::<Infallible, PaymentEnd>(Received::Seen(Seen::Other)),
            Step::Wait
        );
    }

    #[test]
    fn an_aside_is_passed_on() {
        assert_eq!(
            step::<_, PaymentEnd>(Received::Seen(Seen::Aside(7))),
            Step::Aside(7)
        );
    }

    /// A stream of these events, then an error that ends a follow still waiting.
    struct Sent(std::vec::IntoIter<StreamEvent>);

    impl Stream for Sent {
        fn next(&mut self) -> impl Future<Output = Result<Option<StreamEvent>, ClientError>> {
            let spent = || connect(io::ErrorKind::PermissionDenied);
            std::future::ready(self.0.next().map(Some).ok_or_else(spent))
        }

        fn resubscribe(&mut self) -> impl Future<Output = Result<(), ClientError>> {
            std::future::ready(Ok(()))
        }
    }

    /// Follows the invoice at `/invoices/07` over its expiry at `path`, a read giving `read`.
    async fn follow_expiry(
        path: &str,
        read: Option<InvoiceEnd>,
    ) -> Result<InvoiceEnd, Box<dyn Error>> {
        let data = format!(r#"{{"path":"{path}"}}"#);
        let event = parse_event("invoice_expired", &data).unwrap();
        let mut read = Some(read);
        follow(
            Sent(vec![event].into_iter()),
            |event| seen_invoice(event, "/invoices/07"),
            move || std::future::ready(Ok(read.take().expect("one read"))),
            |end| end,
            |_| {},
        )
        .await
    }

    #[tokio::test]
    async fn an_invoice_read_open_after_its_expired_event_ends_as_expired() {
        let end = follow_expiry("/invoices/07", None).await;
        assert_eq!(end.unwrap(), InvoiceEnd::Expired);
    }

    #[tokio::test]
    async fn an_invoice_read_paid_after_its_expired_event_ends_as_paid() {
        let paid = Paid {
            received: Msat(1_000),
            withheld: Msat(0),
        };
        let end = follow_expiry("/invoices/07", Some(InvoiceEnd::Paid(paid))).await;
        assert_eq!(end.unwrap(), InvoiceEnd::Paid(paid));
    }

    #[tokio::test]
    async fn another_invoices_expired_event_does_not_end_a_follow() {
        let end = follow_expiry("/invoices/08", None).await;
        let error = end.unwrap_err();
        let error = error.downcast_ref::<ClientError>();
        assert!(error.is_some_and(|error| !error.unavailable()), "{error:?}");
    }
}
