# Spec 01: Surfaces

## Motivation

The wallet is a library: the pure core and the node shell around LDK Node
(spec 00). A surface wraps it and decides nothing. On a desktop, a daemon
hosts the library and keeps its node running, and the CLI is a client of the
daemon's API. A mobile app embeds the library in its own process and starts
it on launch or when an LSPS5 notification wakes it (spec 00, Waking a
mobile surface).

Lightning's speed is part of the product, and so is a wallet that is there
when a payment arrives. A node that runs only while a command does fails
both:

- every send or receive first pays for a node start and the channel's
  reestablishment with the LSP;
- the node stops before what the command began has settled, so the outcome
  must arrive within the command or not at all;
- payments arriving, an LSP that withheld more than it quoted, and later
  LSPS5 requests happen when they happen, not while a command runs.

**Rejected: a node per CLI command.** For the reasons above. A command that
started the node itself when no daemon runs would bring all of them back as
a second path, and is rejected with it.

**Rejected: why a payment failed, kept in LDK Node's payment store.** A
patch adding the reason to LDK Node's `PaymentDetails` would cover sends and
payments the store has a record of. It has none for an invoice until a
payment to it is claimable, nor for a first payment refused for its fee
(Evidence), so the wallet would still keep invoice records of its own, and
the reasons would be split across two stores. The wallet keeps them all in
its own records; LDK Node's store stays the truth for what a payment is.

**Rejected, until a remote client exists: TCP with a credential.** Every
client the design has runs as the user on the daemon's machine; the mobile
app embeds the library instead. A TCP port is reachable by every local
user, so it needs a credential the daemon stores and checks, a bearer token
or a macaroon. A Unix socket only the user can open needs none. A macaroon,
which can be narrowed (receive only, a spending cap), is the candidate once
a remote client is designed (Open Questions).

**Rejected: gRPC.** It needs a schema compiler and generated clients for
every surface. HTTP with JSON bodies needs neither, and Server-Sent Events
carry the event stream over plain HTTP; a client needs only an HTTP client
that can dial a Unix socket.

## Behavior

### Processes

- One daemon runs the node for a data dir, from its start until it is
  stopped. No CLI command runs a node.
- On SIGINT or SIGTERM the daemon ends its event loop, stops the node and
  exits. A second signal while it stops exits at once, as a kill (Failure
  Modes).
- A mobile surface embeds the library and runs its node in the app's
  process; its own spec covers when it starts and stops.

### The API

- The daemon serves HTTP with JSON bodies on a Unix socket, at the path its
  configuration names, and on nothing else. Amounts are integers in
  millisatoshis, in fields whose names say so.
- The socket is only the daemon's user's. Its directory must be owned by
  that user and open to no one else: the daemon creates it so when it is
  missing, and refuses to start, naming it, when it is not. The socket is
  created with no permission for group or others, and the daemon refuses
  a connection whose peer, by the credentials the system reports, is
  another user. On Linux the directory alone keeps other users out; the
  socket's mode and the peer check hold where the directory's does not
  (Evidence).
- At start the daemon tries its socket's path. If a daemon answers, it
  refuses to start, naming the path. A socket file nothing answers on is
  removed; anything else at the path refuses the start, so a mistyped path
  never deletes a file. This is not a lock: two daemons starting together
  can both pass it (Open Questions, A lock on the data dir).
- On stopping, the daemon removes its socket file.
- A command returns without waiting for a payment to settle:
  - `receive` returns the invoice once it exists;
  - `pay` returns the payment's ID once the node has accepted the send. A
    send refused before it starts, for an expired invoice, no usable
    channel or the node's own refusal, is the command's error.
- A request carries the fee limits for what it does: `pay` the routing-fee
  limit, `receive` the liquidity-fee limits (spec 00, Fees the user sets).
  A limit the request leaves out is the daemon's configured one; a limit
  missing from both refuses the request.
- `events` is a stream of Server-Sent Events: every wallet event, to every
  client connected, in the order the wallet saw them.
- An event says that something changed; what a payment or invoice now is
  comes from the API's reads. A client subscribes before it reads, so a
  change between the two still reaches it. Events are not replayed to a
  client that connects later.
- A client too slow to keep up with the stream is told it fell behind and
  disconnected. It reconnects and reads again.

### Invoices and sends

- An invoice is open from when `receive` makes it until it is paid or it
  expires; those are its only ends.
- A payment to an open invoice that is failed back leaves the invoice open,
  since the payer can retry. Each one is an event naming why, as LDK Node
  reports it: one of its own refusals, or LDK's (spec 00, Evidence on the
  fork, which also says where it reports `Other` instead). An LSP that
  withheld more than it quoted is that event with the fee withheld and the
  fee quoted, the counterparty check of spec 00.
- When an open invoice's expiry passes, the wallet raises an event for it,
  from its own clock; LDK raises none.
- The wallet records each invoice it makes until it ends, with the reason
  its latest failed payment was failed back. A failure for a payment hash
  the wallet has no open invoice for is not recorded, so a payer cannot grow
  what the wallet keeps.
- A send is pending until it succeeds or fails. The wallet records why a
  send failed, as LDK gave it. A send refused before it starts is the
  command's error and leaves no record of the wallet's.
- CLI `receive` prints the invoice, then follows the stream until the
  invoice is paid or expires, printing each failed payment. CLI `pay`
  follows its send until it settles. Ctrl-C stops the CLI following; the
  invoice stays open and the send goes on.

### Start

- The daemon serves the API once its node has started. A send or receive
  made before the channel with the LSP is reestablished waits for it up to a
  bound, then is refused (spec 00, Failure Modes).
- A balance is read from the running node. Its chain view is kept current by
  LDK Node's background sync, not by the read (Evidence).

## Boundaries

The library owns the node, the event loop and every payment decision. The
daemon owns the process, its configuration, its signals and the API
listener. The CLI owns parsing commands, calling the API and rendering what
comes back.

The wallet's records of invoices and failed sends live in the data dir
beside the node's store, and share its backup (spec 00, Open Questions,
Recovery from the seed alone).

The daemon's configuration names the data dir, the chain source, the LSP,
the default fee limits and the API socket's path. The CLI needs only the
socket's path.

The API can spend the wallet's funds. A client that can open the socket is
trusted with everything the API does, as the user. The API never returns
the seed or other key material.

## Failure Modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| The daemon is not running | The CLI refuses each command, naming the socket it tried | Unaffected; nothing moved |
| A process of another user connects to the socket | The daemon refuses the connection | Unaffected; nothing moved |
| The socket's directory is open to other users | The daemon refuses to start, naming the directory | Unaffected; nothing moved |
| The CLI stops following (Ctrl-C, a closed terminal) | Nothing in the daemon changes: the invoice stays open, the send goes on | Unaffected |
| The daemon restarts | Events in between are not replayed; the CLI reads state again | Unaffected |
| The wallet's records are lost, the node's store kept | Open invoices are no longer listed, and why payments failed is gone. A payment to an open invoice is still claimed, since claiming needs no record of the wallet's (Evidence) | The wallet's, once claimed; the payer's until then |
| The daemon is killed, or quit with a second signal while it stops | The next start resumes from what LDK Node last persisted. LDK Node writes the channel manager before the channel monitors it changed, so a kill does not leave the manager behind them (Evidence) | Unaffected |
| A second daemon starts on the same data dir | It refuses to start if the first already answers on the same socket path. Otherwise, with another path or while the first is still starting, neither the daemon, LDK Node nor its store refuses it (Evidence) | At risk: two nodes write one store, each over the other's channel state (inference; Open Questions) |
| A client falls behind the event stream | It is told so and disconnected; it reconnects and reads again | Unaffected |

## Constraints

- No client polls: a client waits on the event stream.
- Only the daemon's own user reaches the API.
- Amounts on the API are integer millisatoshis, never floats (AGENTS.md).

## Evidence

Read on 2026-11-17, except unix(7), read on 2026-11-18.

- A channel manager read back behind its channel monitors force-closes
  those channels: "If the deserialized version is out-of-date compared to
  the [`ChannelMonitor`] ... those channels will be force-closed based on
  the `ChannelMonitor` state" (`ChannelManager` docs, "# Persistence",
  `lightning/src/ln/channelmanager.rs:2753-2769` at `d7a9806`).
- LDK Node builds its `ChainMonitor` deferred
  (`ChainMonitor::new_async_beta(..., true)`, `src/builder.rs:2009-2021` at
  `b94c8d3`). Deferred, monitor updates "are queued internally and must be
  flushed by the caller", which "allows the caller to ensure that the
  [`ChannelManager`] is persisted before its associated monitors, avoiding
  the risk of force closures from a crash between monitor and channel
  manager persistence" (`lightning/src/chain/chainmonitor.rs:405-421` at
  `d7a9806`). LDK's background processor writes the manager, then flushes
  the monitor operations queued before it
  (`lightning-background-processor/src/lib.rs:1133-1150` at `d7a9806`).
- Neither LDK Node `b94c8d3` nor lightning-persister `d7a9806` locks its
  storage dir: `build_with_fs_store` opens `fs_store` under it with no lock
  (`src/builder.rs:791-799`), and neither `src/` calls `flock`, `try_lock`
  or `lock_exclusive` on a file.
- LDK Node syncs in the background by default: `ElectrumSyncConfig::default`
  sets `background_sync_config: Some(BackgroundSyncConfig::default())`
  (`src/config.rs:698-706` at `b94c8d3`), every 30 s for the Lightning wallet
  and 80 s for the on-chain one (`src/config.rs:28-29`).
- LDK Node creates no payment record when it makes a BOLT11 invoice
  (`receive_inner`, `src/payment/bolt11.rs:102-124` at `b94c8d3`). It
  creates one when a payment to the invoice is claimable
  (`src/event.rs:1121`, `1168-1205`), after its checks on a skimmed fee
  (`src/event.rs:998-1063`), so a first payment refused for its fee leaves
  no record. Inference: the store cannot say which invoices are open, nor
  hold why a first payment failed; the wallet records both.
- LDK Node's `PaymentDetails` has no field for why a payment failed
  (`src/payment/store.rs:62-86` at `b94c8d3`); the reason is only on the
  `PaymentFailed` event.
- An arriving payment to an invoice the node made carries its preimage in
  `PaymentPurpose::Bolt11InvoicePayment`; LDK Node refuses as unknown only
  a payment with no record and no preimage (`src/event.rs:1065-1084` at
  `b94c8d3`). Inference: claiming needs no record of the wallet's own.
- unix(7) (Linux man-pages 6.20, 2026-02-08), "Pathname socket ownership
  and permissions": "In the Linux implementation, pathname sockets honor
  the permissions of the directory they are in." "On Linux, connecting to
  a stream socket object requires write permission on that socket ... on
  some systems (e.g., older BSDs), the socket permissions are ignored.
  Portable programs should not rely on this feature for security." A new
  socket file "has all permissions enabled, other than those that are
  turned off by the process umask(2)", so its mode is set by the umask at
  bind, not after it. `SO_PEERCRED` "returns the credentials of the peer
  process connected to this socket"; it is Linux's, and other systems have
  their own call for it (unchecked).
- Server-Sent Events: the HTML Living Standard, "Server-sent events"
  (`text/event-stream`), served over plain HTTP.

## Open Questions

- **A remote client.** Nothing in the design has one. Settled by a surface
  that needs one, with how it authenticates; a macaroon over TCP is the
  candidate.
- **A lock on the data dir.** LDK Node should refuse a second node on its
  storage dir, and release the lock only after its stop has awaited the
  tasks it aborts (`src/runtime.rs:206-231` at `b94c8d3`). Settled by a
  patch to LDK Node, upstream or the wallet's.
- **Reasons LDK Node loses.** The fork reports `Other` for a payment
  replayed after a restart, and for the later parts of a refused multi-part
  payment (spec 00, Evidence on the fork). Settled by the fork's upstream
  pull request.
- **The channel becoming usable again.** LDK Node raises no event when the
  channel with the LSP is usable after a start, so the wait before a send
  or receive polls for it. Settled by an LDK Node event for it.
