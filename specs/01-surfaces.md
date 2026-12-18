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

**Rejected: an endpoint per command (`receive`, `pay`).** An invoice and a
send each live past the request that made them and are read back later. As
resources each has a path, the request that makes one is a `POST` to its
collection, and its state is a `GET` of that path.

**Rejected: the wallet's records as files, one per record.** They wrote
atomically, but each change rewrote a whole file, nothing spanned two
records, and every query was a directory walk. A database gives
transactions and indexes for what the wallet keeps next.

**Rejected: the wallet's records in LDK Node's store.** They would follow
LDK Node's choice of persistence and its key-value interface. The wallet's
data is its own, kept apart whatever store LDK Node uses.

**Rejected: the system's SQLite.** Linked from the host, its version would
follow the host, not `Cargo.lock`, and the supply-chain audit could not see
it; a mobile build bundles SQLite anyway. Bundled, one version runs
everywhere.

**Rejected: gRPC.** It needs a schema compiler and generated clients for
every surface. HTTP with JSON bodies needs neither, and Server-Sent Events
carry the event stream over plain HTTP; a client needs only an HTTP client
that can dial a Unix socket.

## Behavior

### Processes

- One daemon runs the node for a network's directory of a data dir, from
  its start until it is stopped. No CLI command runs a node.
- On SIGINT or SIGTERM the daemon ends its event loop, stops the node and
  exits. A signal while it starts stops the node once it has started. A
  second signal while it starts or stops exits at once, as a kill (Failure
  Modes).
- A mobile surface embeds the library and runs its node in the app's
  process; its own spec covers when it starts and stops.

### The data dir

- The wallet runs on one network, which its configuration names: `regtest`
  or `signet` (spec 00, Boundaries); any other name is refused as the
  configuration is parsed, naming it. The data dir holds a directory for
  each network a wallet has run on, named for it, `<data_dir>/<network>/`,
  and everything the specs place in the data dir is in the configured
  network's: the lock file, `mnemonic` (spec 02), `wallet.sqlite`, LDK
  Node's log, and its store unless the host passes one of its own
  (Start).
  A wallet never opens another network's directory, so a node's state is
  never read on a network it was not made for. LDK Server lays its storage dir out the same way; LDK Node takes
  the directory it is given (Evidence).
- The wallet takes an exclusive lock on a lock file in the data dir, beside
  its own records, before it opens them. Once its records are open it holds
  the lock until its process ends; a start that fails before then releases
  it. A start on a data dir whose lock is held, by a wallet in this process
  or another, is refused, naming the lock file, before the wallet's records
  or the node's store are read. A killed daemon leaves no lock behind
  (Evidence).
- The lock outlives the node's stop because a store write the node started
  can outlive it on the runtime's blocking pool (Evidence). A stopped
  wallet's data dir is therefore not free for another start until its
  process has ended (Open Questions).
- The lock is the wallet's. LDK Node takes none, so another program running
  LDK Node on the data dir is not refused (Open Questions).

### The wallet's store

- The wallet keeps its own records in `wallet.sqlite` in the data dir, a
  SQLite database apart from LDK Node's persistence. SQLite is bundled
  through rusqlite. One build links one SQLite, so LDK Node's own SQLite
  store, if chosen, must take the same rusqlite (Evidence).
- The store is created mode 0600, and an existing one is made 0600 as it
  opens; SQLite gives its `-wal` and `-shm` files the database's mode
  (Evidence).
- Each change is one transaction, in write-ahead-log mode with `synchronous`
  `FULL`, so a record survives a crash once its write returns (Evidence).
  Committed records can sit in `wallet.sqlite-wal` until a checkpoint, so
  the store is the database with its `-wal`: a copy of one without the
  other can lose records. Only the wallet holding the data dir's lock opens
  it.
- The schema is versioned by SQLite's `user_version`. A start brings an
  older schema up to the wallet's in one transaction; a newer one, written
  by a later wallet, refuses the start, naming both versions.
- Schema 1 holds `invoices`, each invoice the wallet made by its payment
  hash, with its BOLT11 text and why its latest payment was failed back,
  and `sends`, why the latest attempt at each send failed, by its payment
  hash. A failure is text: the reason's code as the API names it, then,
  each after a space, what the LSP withheld and what it quoted in
  millisatoshis where those are why, as `lsp_overcharged 2000000 1000000`.
  A change to that text is a change to the schema.
- Schema 2 adds `splice_ins`, each splice-in by its `user_splice_id`, and
  schema 3 `onchain_payments`, each send on chain by its `id`, with what
  spec 03, Records and restarts, keeps of each, written before LDK sees it.

### The API

- The daemon serves HTTP with JSON bodies on a Unix socket, at the path its
  configuration names, and on nothing else.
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
  never deletes a file. The daemon does this only while it holds the data
  dir's lock, so a second daemon of the same data dir is refused before it
  reaches the socket. Daemons of different data dirs or networks given one
  path can both pass it when they start together (Failure Modes).
- On stopping, the daemon removes its socket file.
- The API is resources, each at its own path, read with `GET` and created
  with `POST` to its collection:

  | Path | Method | What |
  |---|---|---|
  | `/node` | `GET` | The node: `id`, its public key |
  | `/addresses` | `POST` | A new address of the node's on-chain wallet: `address` (spec 03) |
  | `/balance` | `GET` | `spendable_msat`, `pending_msat` (spec 00, One balance), `pending`, the parts of `pending_msat`, each an `amount_msat` and a `reason`, with that reason's fields (spec 03, The balance), `uncounted`, whether funds are left out of both numbers (spec 03), and `synced_at`, when its chain view last synced |
  | `/channels` | `GET` | The node's channels, the one with the LSP among them: `channel_id`, `counterparty`, the peer's node ID, `state`, one of `opening`, `usable`, `offline` (ready but not live: its peer not connected or the channel not yet reestablished) or `closing` (a cooperative close begun and not yet signed; a channel whose close is signed or forced is not listed), `capacity_msat`, `spendable_msat` and `receivable_msat`, `funding_txid`, `funding_vout` and `confirmations`, the splice's once a splice locks and null until the funding is negotiated (`confirmations` also where LDK Node does not report it), `zero_conf`, whether its current funding locks unconfirmed, and `commitments`, one of `zero_fee`, `anchors` or `other`, these two null until the node knows them |
  | `/invoices` | `POST` | Makes an invoice from `amount_msat`, `description` and `expiry_secs`, within the daemon's liquidity-fee limit |
  | `/invoices/{payment_hash}` | `GET` | An invoice: `payment_hash`, `bolt11`, `amount_msat`, `description`, `expires_at` and `state`, one of `open`, `paid` or `expired`; once paid, `received_msat` and `withheld_msat`; while open, `failure`, why its latest payment was failed back, as an event gives it |
  | `/payments` | `POST` | Sends to `bolt11` within the routing-fee limit, and `amount_msat` for an invoice that names no amount |
  | `/payments/{payment_hash}` | `GET` | The send to an invoice, every attempt at it one resource: `payment_hash`, `amount_msat` and `state`, one of `pending`, `succeeded` or `failed`; once succeeded, `fee_msat`, null where LDK does not know it; once failed, `failure`, why the latest attempt did, where the wallet recorded it |
  | `/onchain-payments` | `POST` | Sends to `address` its `amount_msat`, a whole number of satoshis, or everything when `all` is true, exactly one of the two, at `fee_rate_sat_per_vb` if given and otherwise at the estimate within the on-chain fee-rate limit; `below_estimate`, true to allow a given rate under the estimate; `id`, 32 bytes as hex, is the client's (spec 03) |
  | `/onchain-payments/{id}` | `GET` | A send on chain: `id`, `address`, `amount_msat`, `fee_rate_sat_per_vb`, `estimate_sat_per_vb`, the estimate it was made against, and `state`, one of `negotiating`, `confirming`, `confirmed`, `conflicted` or `failed`; once signed, `txid`, `fee_msat` and `confirmations`; once failed, `failure` |
  | `/onchain-payments/{id}/bump` | `POST` | Replaces a `confirming` send's transaction at `fee_rate_sat_per_vb` (spec 03) |
  | `/events` | `GET` | The event stream |
  | `/openapi.json` | `GET` | An OpenAPI document of the API, generated from the routes it serves |

- `/channels` gives a channel's details, for a client to show on request
  and to check spec 00's One channel rules against. The balance a client
  shows is `/balance` alone: a channel's `spendable_msat` and
  `receivable_msat` are details of it, never shown as a second balance
  (spec 00, One balance).
- A `POST` returns without waiting for a payment to settle: `201 Created`
  and the resource, with the new resource's path in `Location` when the API
  gives it a path to read back (`/invoices/{payment_hash}`,
  `/payments/{payment_hash}` and `/onchain-payments/{id}`). `POST
  /addresses` returns `201 Created` and the address with no `Location`, as
  an address has no path to read back. An invoice is
  returned once it exists, open; a send once the node has accepted it,
  pending. A send the wallet refuses, for an expired invoice, no usable
  channel or a rule of its own, creates nothing and is the request's
  error. A send the node refuses as it begins, for no route within the
  limit among others, is the request's error too, but the node records it
  failed, so it reads as a failed send that a later `POST` tries again
  (Evidence). A `POST` to `/payments` for an invoice whose send has
  failed tries it again: `200 OK`, the same path, the send pending again.
  One for an invoice whose send is pending or succeeded is `409 Conflict`,
  with the send's path in `Location`. A send on chain is keyed by the
  client's `id` instead, the same way, except that one reusing an `id` with
  a different request is `409` too (spec 03, Sends on chain).
- Fields are `snake_case`, and the values of a field with a fixed set of
  them are lowercase strings. Hashes are lowercase hex, as Lightning and
  Bitcoin tools write them. Amounts
  are integer millisatoshis in fields ending `_msat`, written as decimal
  strings, since a JSON number is exact only to 2^53 and an amount in
  millisatoshis can exceed it (Evidence). An on-chain fee rate is a whole
  number of sat/vB, in a field ending `_sat_per_vb`. Times are RFC 3339
  strings in UTC
  (Evidence); a duration is whole seconds, in a field ending `_secs`.
- A send may carry its routing-fee limit (spec 00, Fee limits). One the
  request leaves out is the daemon's configured one, and with none
  configured, the library's default. An invoice carries no liquidity-fee
  limit: the daemon's configured one, or the library's default, applies to
  every receive. A send on chain may carry its own fee rate; without one, the
  on-chain fee-rate limit applies, the daemon's or the library's default,
  as it does to a splice-in, which has no request to carry one (spec 03,
  Fee rate). The daemon needs no fee limit to start.
- An error is a Problem Details object (RFC 9457),
  `application/problem+json`: `type` is a path under `/problems/`, one per
  failure mode (Evidence); `title` summarizes it; `detail` says what
  happened and what would let the request through; `causes` is the error
  with every cause it carries, outermost first; and further members carry
  its structured fields, such as the limit that refused it. A request the
  router refuses before any route runs, for a path with no resource, a
  method the resource does not take, or a body that is not JSON or does
  not fit the route, is a Problem Details object too.
- The status says who can fix it: `400` for a request that does not parse or
  whose body has the wrong shape, `413` for a body too large, `415` for a
  body that is not JSON, `404` for a resource that does not exist, `405` for
  a method its resource does not take, `409` for a request the wallet's
  state refuses (no channel with the LSP yet for a Lightning send, a send
  already pending or succeeded, a send on chain's `id` reused for a
  different request, a bump of a send on chain that is not
  confirming, a send on chain or a receive needing inbound while a splice
  of the wallet's is unlocked), `422` for one a rule refuses (an
  amount of zero, an amount over the most a send on chain can carry, an
  on-chain amount that is not whole satoshis, an address of another network,
  an invoice of another network (Evidence), a fee rate below 1 sat/vB, too
  low to replace, or under the estimate without `below_estimate`, an
  amount named for an invoice that names its own or missing for one that
  names none, a send to an invoice the wallet made, a fee over its limit,
  a receive needing inbound whose `our_to_self_delay`, amount or expiry no quote of the LSP's
  allows or serves (spec 00, Failure Modes), a
  Lightning send whose amount is over the most its next HTLC can carry, an
  expired invoice, the
  node's own refusal of a send), `503` while the wallet cannot answer for
  now (no channel with the LSP usable after the wait for it, the LSP out
  of reach, quoting nothing or failing a liquidity request, a send the node refused with
  no snapshot of the network after the RGS server failed to give one
  (spec 00, Routing), the wallet stopping), and `500`
  for a failure of the wallet's own, such as its node's payment store
  failing to read. LDK Node answers an LSPS2 request that timed out and
  one the LSP refused with one error, so both are `503` (Evidence).
- Why a payment failed, on an invoice, a send or an event, is an object
  whose `reason` names it, with its own fields. An LSP that withheld more
  than it quoted is its own `reason`, with the fee withheld and the fee
  quoted, so a client can raise it apart from the rest.
- `/events` is a stream of Server-Sent Events: every wallet event, to every
  client connected, in the order the wallet saw them. An event's type is
  its `event` field, one of `invoice_paid`, `invoice_expired`,
  `invoice_payment_failed`, `payment_succeeded`, `payment_failed`,
  `onchain_received`, `splice_in_started`, `splice_in_held`,
  `splice_in_confirmed`, `splice_in_failed`, `onchain_payment_confirming`,
  `onchain_payment_confirmed`, `onchain_payment_conflicted`,
  `onchain_payment_failed` (spec 03, Events) and `lagged`. The data of each
  but `lagged` names the resource it is about, by path.
- An event says that something changed; what a payment or invoice now is
  comes from the API's reads. A client subscribes before it reads, so a
  change between the two still reaches it. Events are not replayed to a
  client that connects later.
- A client too slow to keep up with the stream is told it fell behind, by
  an event of type `lagged`, and disconnected. It reconnects and reads
  again.

### Invoices and sends

- An invoice is open from when the wallet makes it until it is paid or it
  expires; those are its only ends. It expires once LDK can no longer
  claim a payment to it, four hours past the expiry the invoice states
  (Evidence), so neither end gives way to the other. `expires_at` is the
  invoice's own expiry, the one a payer's wallet keeps to.
- A payment to an open invoice that is failed back leaves the invoice open,
  since the payer can retry. Each one is an event naming why, as LDK Node
  reports it: one of its own refusals, or LDK's (spec 00, Evidence on the
  fork, which also says where it reports `Other` instead). An LSP that
  withheld more than it quoted is that event with the fee withheld and the
  fee quoted, the counterparty check of spec 00.
- When an open invoice expires, the wallet raises an event for it, from
  its own clock; LDK raises none. It sleeps to the next deadline, at most
  60 s at a time, reading its wall clock on each wake: a monotonic timer
  does not run while the machine is suspended, so an event is late by at
  most that after a suspend. An invoice that expired while the daemon was
  down raises no event; a read of it says it expired.
- The wallet records each invoice it makes, with the reason its latest
  payment was failed back, which a read shows only while the invoice is
  open; a payment received drops it. A failure for a payment hash the
  wallet made no invoice for is not recorded, and a record holds one reason
  at most, so a payer cannot grow what the wallet keeps.
- A send is pending until it succeeds or fails, and pending again when a
  failed send is tried again. The wallet records why its latest attempt
  failed, as LDK gave it, as it handles the failure's event, which LDK Node
  queues after its store marks the send failed: a read between the two
  finds the send failed with no reason, which the event names. A retry
  removes the record before it begins, so a retry made before that event is
  handled can find the earlier attempt's reason, and one the node refuses
  as it stops loses it. A send refused before it starts is the
  request's error and leaves no record of the wallet's.
- CLI `receive` prints the invoice, then follows the stream until the
  invoice is paid or expires, printing each failed payment. CLI `pay`
  follows its send until it settles; to an address, until its transaction
  is broadcast or it fails (spec 03, The CLI). Ctrl-C stops the CLI
  following; the invoice stays open and the send goes on.
- The library follows an invoice or a send to its end for a surface that
  embeds it, as the CLI does over the event stream. It subscribes before
  its first read, and reads again after each event that may have ended it,
  after missing events and once the event loop ends, so only a read
  decides the end; a payment still not ended then fails, naming why the
  loop ended. A payment
  failed back to the invoice while it follows is passed to the caller, and
  the invoice stays open. A send first read between LDK Node marking it
  failed and the wallet recording why ends with no reason.

### Start

- The library's start builds LDK Node's SQLite store (`ldk_node_data.sqlite`,
  mode 0600) in the data dir, as the daemon's does, or takes a store the host
  built, such as LDK Node's VSS store keyed from the mnemonic's entropy. If a
  legacy `fs_store/` exists in the data dir without `ldk_node_data.sqlite`,
  the default start refuses rather than silently opening an empty store; a
  host reading an older filesystem store calls `start_with_fs_store`. Which
  of LDK Node's stores the library compiles is the host's choice of the
  library's features: `storage-sqlite`, on by default, `storage-filesystem`
  and `storage-vss` (Evidence). The wallet's lock covers the data dir, not a
  store passed in.
- The library's `aws-lc-rs` feature, on by default, gives LDK Node its
  rustls provider. A host that turns it off installs a provider before
  the start, or LDK Node refuses the build (Evidence).
- By default LDK Node writes its log to `ldk_node.log` in the data dir at
  `Debug` level (Evidence). The library's settings let a host route LDK
  Node's logs to the `log` facade, or to another file path and log level,
  instead.
- The daemon serves the API once its node has started. A send or receive
  made before the channel with the LSP is reestablished waits for it up to a
  bound, then is refused (spec 00, Failure Modes).
- A balance is read from the running node. Its chain view is kept current by
  LDK Node's background sync, not by the read (Evidence). The library's
  settings let a host override the on-chain wallet's background sync interval
  (default LDK Node's 80 s, at least LDK Node's 10 s minimum; Evidence).
- The library also reports a snapshot of the node's runtime state for
  surfaces that display diagnostics: whether the node is running, whether
  its peer connection to the LSP is live, its network graph's node and
  channel counts, the last successful sync times of its Lightning and
  on-chain wallets, and the generation timestamp of the last applied RGS
  snapshot (each null until synced or applied; Evidence).
- A balance says how current it is: `synced_at` is the older of the node's
  Lightning and on-chain wallets' last successful syncs, as a close or a
  confirmation either has not seen is missing from it, and null until both
  have synced. A failed background sync reaches no caller, event or status
  of LDK Node's, only its log, and LDK Node keeps these times across
  restarts (Evidence), so `synced_at` is how a client learns the view is
  old. It says when the chain source last answered, not whether the chain
  source is itself behind the chain's tip. A client warns when it is null
  or older than an age the user sets; the CLI's is 300 s unless set, past
  three missed on-chain syncs. The daemon and the CLI share a host, so its
  age is read on the clock that timed the sync.

## Boundaries

The library owns the node, the event loop and every payment decision. The
daemon owns the process, its configuration, its signals and the API
listener. The CLI owns parsing commands, calling the API and rendering what
comes back.

The wallet's records of invoices, failed sends, splice-ins and sends on
chain live in the data dir, beside the node's store unless the host passed
its own (Start). A restore needs none
of them (spec 02, Recovery from the mnemonic alone).

The daemon's configuration names the network, the data dir, the chain
source, the LSP, overrides of LDK's room for a new network graph, of the
on-chain wallet's sync interval and of the defaults of the liquidity-fee,
routing-fee and on-chain fee-rate limits and of the splice-in fee share, and
the API socket's path. It comes from flags, each
of which an environment variable can set instead, and from no file: a
service manager sets either, and each value parses into the library's own
type. The network has no default: a wallet runs on the network it is told
to, and `init`, `restore` and `show-seed` take it too (spec 02). The
socket's path defaults to `tender/<network>/tenderd.sock` under
`XDG_RUNTIME_DIR`, a directory that is the user's alone, so daemons of two
networks have two sockets; with neither a path nor that variable the daemon
refuses to start (Evidence). The CLI needs only the socket's path: the one
it is given, or else the network's default under `XDG_RUNTIME_DIR`, so a
CLI given no path refuses the command unless it has both a network and
that variable.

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
| The chain source is unreachable when the daemon starts | The daemon refuses to start, naming LDK Node's error: `Node::start` asks it for fee rates and syncs the Lightning wallet from it first (Evidence) | Unaffected; nothing moved |
| The chain source stops answering a running daemon | The balance answers from the node's last chain view, `synced_at` saying when; the CLI warns once that is older than the age the user sets. A close the LSP tells the node of over their connection is seen; one it does not, and every confirmation, is not seen until the chain source answers | The wallet's while the outage is shorter than the `to_self_delay` the wallet set the LSP. Past it, a revoked commitment the LSP broadcast can go unpunished, and what it took becomes the LSP's (Evidence) |
| A balance is read just after the daemon starts | The Lightning wallet syncs as the node starts; until the on-chain wallet's first background sync ends, the balance is the on-chain view the node last persisted and `synced_at` is from the run before, or null on a node's first start; the CLI warns if it is older than the age the user sets, or null | Unaffected |
| The wallet's records are lost, the node's store kept | No invoice the wallet made can be read, open or ended, and why payments failed is gone. A payment to an open invoice is still claimed, since claiming needs no record of the wallet's (Evidence) | The wallet's, once claimed; the payer's until then |
| An invoice's record holds something that is not one | Reading that invoice answers a `500` naming the record. The wallet records nothing to it, so a failed payment's reason is not kept, and its events still go out | Unaffected; a payment to it is still claimed |
| The wallet's store cannot be read or written as the event loop records an event | The wallet's events stop: the event being recorded is left unhandled and replays on the next start, and `/events` answers `503` naming the record | Unaffected; a payment is still claimed, and recorded when its event replays |
| A send's record holds something that is not a reason, or cannot be read | Reading that send answers a `500` naming the record | Unaffected; the send is the node's |
| A send's record cannot be removed before a retry | The retry answers a `500` naming the record, and is not sent | Unaffected; nothing moved |
| The daemon is killed, or quit with a second signal while it starts or stops | The next start resumes from what LDK Node last persisted. LDK Node writes the channel manager before the channel monitors it changed, so a kill does not leave the manager behind them (Evidence) | Unaffected |
| The wallet's store cannot be opened, is not a database, or its upgrade fails | The daemon refuses to start, naming the store and the cause; nothing is recreated | Unaffected; nothing moved |
| The data dir is on a network filesystem | Both `wallet.sqlite` and LDK Node's `ldk_node_data.sqlite` use WAL mode with `synchronous = FULL` and refuse to open when either cannot be confirmed; a network filesystem may still fail to open or corrupt/lose records because WAL does not work over one (Evidence) | At risk: the wallet's records and funds (channel monitors live in `ldk_node_data.sqlite`) when running on SQLite |
| The wallet's store has a newer schema than the wallet knows | The daemon refuses to start, naming both versions | Unaffected; nothing moved |
| A second daemon starts on the same data dir and network | It refuses to start, naming the data dir's lock file | Unaffected; nothing moved |
| Two daemons of different data dirs or networks, given one socket path, start together | One of them can replace the other's socket file; the CLI reaches only the daemon that bound last. When the other stops, it removes that socket file, and neither is reachable | Unaffected; each daemon has its own network's directory |
| A host starts a second wallet in its own process on a data dir on NFS | Nothing refuses it (Evidence) | At risk: two nodes write one store (inference) |
| A program other than the wallet runs LDK Node on the data dir while the wallet does | Nothing refuses it (Evidence) | At risk: two nodes write one store, each over the other's channel state (inference; Open Questions) |
| A data dir's wallet starts on another node store than the one it last ran on: a host's store after SQLite, or the reverse | Starting the default SQLite store when a legacy `fs_store/` exists without `ldk_node_data.sqlite` is refused before opening the store; other switches (such as a host's store after SQLite, or the reverse) are not refused, so LDK Node builds a node with the same keys and none of the channels, and the wallet's records name payments that node does not know (inference) | As when the data dir is lost (spec 02, Failure Modes), the old store kept |
| A host passes one store of its own, such as one VSS store id, to two wallets running at once | Nothing refuses it: the lock covers the data dir, not a store passed in (Start) | At risk: two nodes write one store, each over the other's channel state (inference; Open Questions) |
| A send to an invoice of another network | Refused with `422` before the node sees it, naming the invoice's currency, as BOLT 11's prefix gives it (`tbs` of `lntbs`), and the wallet's network | Unaffected; nothing moved |
| A client falls behind the event stream | It is told so and disconnected; it reconnects and reads again | Unaffected |

## Constraints

- No client polls: a client waits on the event stream.
- Only the daemon's own user reaches the API.
- Amounts on the API are integer millisatoshis, never floats (AGENTS.md).

## Evidence

Read on 2026-11-17, except unix(7) on socket permissions, read on
2026-11-18, and the entries on LDK Node's cancelled writes, tokio's
shutdown, std's file lock, flock(2) and fcntl_locking(2), the XDG Base
Directory Specification, unix(7) on a socket path's size, the HTTP crates,
RFCs 9110, 9457 and 7493, LDK's claim window, LDK Node's LSPS2 errors and
its BOLT11 send, read on 2026-11-19, and the lines cited at LDK Node
`5138502`, read on 2026-11-26.

- A channel manager read back behind its channel monitors force-closes
  those channels: "If the deserialized version is out-of-date compared to
  the [`ChannelMonitor`] ... those channels will be force-closed based on
  the `ChannelMonitor` state" (`ChannelManager` docs, "# Persistence",
  `lightning/src/ln/channelmanager.rs:2753-2769` at `d7a9806`).
- LDK Node builds its `ChainMonitor` deferred
  (`ChainMonitor::new_async_beta(..., true)`, `src/builder.rs:2090-2102` at
  `ef03aee`). Deferred, monitor updates "are queued internally and must be
  flushed by the caller", which "allows the caller to ensure that the
  [`ChannelManager`] is persisted before its associated monitors, avoiding
  the risk of force closures from a crash between monitor and channel
  manager persistence" (`lightning/src/chain/chainmonitor.rs:405-421` at
  `d7a9806`). LDK's background processor writes the manager, then flushes
  the monitor operations queued before it
  (`lightning-background-processor/src/lib.rs:1133-1150` at `d7a9806`).
- Neither LDK Node `ef03aee` nor lightning-persister `d7a9806` locks its
  storage dir: `build_with_fs_store` opens `fs_store` under it with no lock
  (`src/builder.rs:811-819`), and neither `src/` calls `flock`, `try_lock`
  or `lock_exclusive` on a file.
- LDK Node can stop while a store write it started is still running. Its
  channel monitor writes are spawned through `RuntimeSpawner`
  (`MonitorUpdatingPersisterAsync`, `lightning/src/util/persist.rs:1267-1329`
  at `d7a9806`), as cancellable tasks (`src/runtime.rs:117-142`, `397-411`
  at `ef03aee`), and `stop` cancels those (`src/lib.rs:1020` at `5138502`).
  A write task polled before the stop has already handed the write, with
  a clone of the filesystem store's inner state, to `spawn_blocking`,
  which a cancelled task does not stop
  (`lightning-persister/src/fs_store/common.rs:663-689`
  at `d7a9806`).
- tokio 1.54.1, `Runtime`, "# Shutdown": "Blocking functions spawned through
  [`Runtime::spawn_blocking`] keep running until they return. The thread
  initiating the shutdown blocks until all spawned work has been stopped.
  This can take an indefinite amount of time. The `Drop` implementation
  waits forever for this"
  (`src/runtime/runtime.rs:30-44`). Inference: once the daemon's runtime has
  shut down, no write the node started is still running.
- std `File::try_lock` (stable since 1.89.0) "currently corresponds to the
  `flock` function on Unix with the `LOCK_EX` and `LOCK_NB` flags"
  (`library/std/src/fs.rs`, the toolchain in `flake.nix`). flock(2) (Linux
  man-pages 6.20, 2026-02-08): the lock "is released either by an explicit
  `LOCK_UN` operation ... or when all such file descriptors have been
  closed", and a second descriptor for the same file, in the same process,
  "may be denied by a lock that the calling process has already placed via
  another file descriptor". On Linux it is denied, which the wallet's tests
  check, except over NFS: there flock is emulated with fcntl(2) record
  locks (flock(2), "NFS details"), which "are associated with the process"
  (fcntl_locking(2), Linux man-pages 6.20), so a second start in the same
  process is not refused.
- LDK claims a payment to an invoice it made until "highest_seen_timestamp
  + invoice_expiry_delta_secs as u64 + 7200", since it adds "two hours
  here as a buffer to ensure we absolutely never fail a payment too early"
  (`calculate_absolute_expiry`, `lightning/src/ln/inbound_payment.rs:271-279`
  at `d7a9806`). `highest_seen_timestamp` is the latest block-header time
  it has seen, and Bitcoin Core accepts a block timestamped up to
  `MAX_FUTURE_BLOCK_TIME`, two hours, ahead of its clock (`2 * 60 * 60`;
  bitcoin/bitcoin `6b83576`). Inference: no payment is claimed later than
  four hours past the expiry an invoice states.
- LDK Node gives a send to a BOLT11 invoice the ID of its payment hash, and
  refuses one whose earlier record is pending or succeeded with
  `DuplicatePayment`; when LDK refuses the send as it begins, other than
  as a duplicate, it records the payment `Failed` and returns
  `PaymentSendingFailed` (`send_internal`, `src/payment/bolt11.rs:156-254`
  at `ef03aee`), or `RouteNotFound` for no route at the fork's `4bd5aaa`
  (spec 00, Evidence).
- LDK Node's LSPS2 client answers a request the LSP did not answer in time
  with `Error::LiquidityRequestFailed` (`src/liquidity/client/lsps2/mod.rs:904-916`
  for the fee request, `961-973` for the buy, at `ef03aee`), the error it
  gives a request the LSP refused (`mod.rs:100-107`). Choosing the quote
  itself, it tries a timed-out
  negotiation, or one the LSP refused with bLIP-52's error 201, up to 3
  times (`LEASE_NEGOTIATION_MAX_ATTEMPTS`, `mod.rs:76`, `85-91`,
  `483-505`), each with a 5 s timeout (`src/liquidity/mod.rs:52`). It
  takes only a quote valid for the invoice's expiry plus 10 minutes and the
  5 s timeout (`min_lease_validity_secs`, `opening_fee_params_valid_for`,
  `mod.rs:133-155`), and the LSP's LDK Node quotes 48 hours ahead
  (`LSPS2_GETINFO_REQUEST_EXPIRY`, `src/liquidity/service/lsps2.rs:48` at
  `ed9f725`, as at `5138502` and `98e4856`;
  24 hours at `179b4b2`, extended in `cb8f52f`).
- rusqlite 0.41.1 with its `bundled` feature builds `libsqlite3-sys` 0.39.1,
  which bundles SQLite 3.54.1 (`sqlite3/sqlite3.h:149`), both crates under
  MIT; read 2026-11-20. RUSTSEC-2026-0459 lists `libsqlite3-sys`
  `>= 0.39.0` as patched (advisory-db, `crates/libsqlite3-sys/
  RUSTSEC-2026-0459.md`, read 2026-11-20). Through `hashlink` and
  `hashbrown`, rusqlite brings `foldhash` 0.2.0, under Zlib.
- SQLite 3.54.1's Unix VFS creates a WAL or journal file "using the same
  permissions as the associated database file" (`findCreateFileMode`,
  `sqlite3/sqlite3.c:47092` in `libsqlite3-sys` 0.39.1), and opens the
  `-shm` file with the database's `st_mode & 0777` (`unixOpenSharedMemory`,
  `sqlite3.c:45688`).
- Cargo links one package per `links` key, and `libsqlite3-sys` declares
  `links = "sqlite3"`. LDK Node `ef03aee`'s `storage-sqlite` takes rusqlite
  `>=0.31.0, <0.40.0` (`Cargo.toml:110`), so it cannot build beside rusqlite
  0.41 until the fork moves to it (spec 00, Evidence).
- LDK Node `c3eb0b6` (read 2026-12-16) builds its filesystem store behind
  `storage-filesystem` (`build_with_fs_store`, `src/builder.rs:857-866`),
  its SQLite one behind `storage-sqlite` (`build`, `774-775`) and its VSS
  one behind `storage-vss` (`build_with_vss_store*`, `885-986`), and any
  `PaginatedKVStore` the caller built with no feature
  (`build_with_store`, `988-994`). Its `storage-sqlite` takes sqlite-thin
  0.1.0 (`Cargo.toml:104`, from `666399f`), which takes `libsqlite3-sys`
  `>=0.28.0`, so it builds beside rusqlite 0.41 on one `libsqlite3-sys`,
  0.39.1. `VssStoreBuilder::new` takes the node's entropy, the URL, a store
  id and the network (`src/io/vss_store.rs:991-995`). `NodeEntropy` prints
  as `NODE ENTROPY` in both `Display` and `Debug`
  (`src/entropy.rs:115-125`). With no rustls `CryptoProvider` installed
  and its `aws-lc-rs` feature off, a build fails with
  `BuildError::TlsCryptoProviderMissing` (`src/builder.rs:247-251,
  1615-1618`).
- Read 2026-12-18, at LDK Node `a85058b` (`f7598ba`, `131a147`).
  `Builder::build` opens `SqliteStore` at `ldk_node_data.sqlite`
  (`src/builder.rs:792-807`, `SQLITE_DB_FILE_NAME` at
  `src/io/sqlite_store/mod.rs:35`). `SqliteStore` creates a new file mode
  `0600` on Unix without tightening an existing one (`mod.rs:402-411`), sets
  `PRAGMA main.journal_mode = 'wal'` and `PRAGMA main.synchronous = 'FULL'`
  before reading `user_version` or running migrations, reads both effective
  values back, and refuses to open with an `io::Error` wrapping
  `DurabilityModeError` when either differs (`configure_durability`,
  `src/io/sqlite_store/mod.rs:59-99, 134-166, 419`). On the default path,
  `Builder::build` maps `DurabilityModeError` to
  `BuildError::KVStoreDurabilityModeUnsupported { pragma, requested,
  effective }` and other setup failures to `BuildError::KVStoreSetupFailed`
  (`src/builder.rs:256-263, 797-805, 2905-2934`).
- SQLite's write-ahead log: "The WAL file is part of the persistent state of
  the database and should be kept with the database if the database is
  copied or moved", and "WAL does not work over a network filesystem"
  (https://sqlite.org/wal.html, read 2026-11-20).
- SQLite's `PRAGMA synchronous`, in WAL mode: with `FULL`, "an additional
  sync operation of the WAL file happens after each transaction commit",
  which "helps ensure that transactions are durable across a power loss";
  with `NORMAL`, "a transaction committed in WAL mode with
  synchronous=NORMAL might roll back following a power loss or system
  crash" (https://sqlite.org/pragma.html#pragma_synchronous, read
  2026-11-20).
- LDK Node syncs in the background by default: `EsploraSyncConfig::default`
  sets `background_sync_config: Some(BackgroundSyncConfig::default())`
  (`src/config.rs:768-777` at `7baa665`, read 2026-12-14), every 30 s for
  the Lightning wallet and 80 s for the on-chain one
  (`src/config.rs:30-31`).
- LDK Node's background loop awaits each sync in turn, the fee-rate update
  every 10 min among them, and drops its result, `let _ =
  self.sync_onchain_wallet(..)` and `let _ = self.sync_lightning_wallet(..)`
  (`src/chain/mod.rs:466-489` at `7baa665`); the sync logs its failure
  (`src/chain/esplora.rs:186-220`, 351-356). A sync that succeeds sets the
  wallet's time in `NodeStatus` (`latest_onchain_wallet_sync_timestamp`,
  `src/chain/esplora.rs:168-177`; `latest_lightning_wallet_sync_timestamp`,
  `339-346`), documented as `None` until the wallet has synced
  (`src/lib.rs:3211-3220`). The times are persisted with the node's metrics
  (`update_and_persist_node_metrics`, `src/io/utils.rs:481`) and read
  back when the node is built (`src/builder.rs:1649`). Esplora holds no
  connection: `Node::start` blocks on the fee-rate update, the
  zero-fee-commitment support check and a Lightning wallet sync, each a
  request to the server (`initialize_wallets`, `src/chain/mod.rs:338-383`,
  called at `src/lib.rs:468-476`), failing the start if any fails, but on
  no on-chain sync. The loop's wallet
  intervals come from `tokio::time::interval`, whose "first tick completes
  immediately" (tokio 1.54.1, `src/time/interval.rs:8-9`), so a node serves
  its last persisted on-chain view until the on-chain wallet's first sync
  ends.
- BOLT 3, "`to_local` Output": the output paying the broadcaster of a
  commitment is spendable by it only after `to_self_delay`, while "If a
  revoked commitment transaction is published, the other party can spend
  this output immediately". Inference: a wallet blind to the chain for
  longer than the delay it set the LSP cannot punish a revoked state the
  LSP broadcast.
- LDK Node creates no payment record when it makes a BOLT11 invoice
  (`receive_inner`, `src/payment/bolt11.rs:90-114` at `ef03aee`). It
  creates one when a payment to the invoice is claimable
  (`src/event.rs:1583`, `1630-1665` at `5138502`), after its checks on a
  skimmed fee (`src/event.rs:1448-1507`) and on unknown required TLVs
  (`1377-1394`), so a first payment refused for either leaves no record.
  The record's amount is net of the fee the LSP withheld
  (`src/event.rs:1652` at `5138502`;
  `src/payment/store.rs:68-76`). Inference: the store cannot say which invoices are open, nor
  hold why a first payment failed; the wallet records both.
- LDK Node's `PaymentDetails` has no field for why a payment failed
  (`src/payment/store.rs:61-91` at `ef03aee`); the reason is only on the
  `PaymentFailed` event.
- An arriving payment to an invoice the node made carries its preimage in
  `PaymentPurpose::Bolt11InvoicePayment`; LDK Node refuses as unknown only
  a payment with no record and no preimage (`src/event.rs:1529-1548` at
  `5138502`). Inference: claiming needs no record of the wallet's own.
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
- XDG Base Directory Specification 0.8 (2021-05-08), `$XDG_RUNTIME_DIR`:
  "The directory MUST be owned by the user, and they MUST be the only one
  having read and write access to it. Its Unix access mode MUST be 0700."
  It is removed when the user fully logs out. unix(7): `sun_path` is "108
  bytes in size" on Linux, so a socket's path holds at most 107 bytes and
  its terminating NUL.
- axum 0.8.9 serves a `tokio::net::UnixListener` through its `Listener`
  trait (`src/serve/listener.rs:46-63`), which a wrapper can implement to
  refuse a connection at accept; tokio 1.54.1's `UnixStream::peer_cred`
  returns the peer's credentials (`src/net/unix/stream.rs:980-981`).
  utoipa-axum 0.3.0's `OpenApiRouter::routes` adds each route to the axum
  router and its utoipa 6.0.0 path to the OpenAPI document in one call
  (`src/router.rs:215-239`), so the document lists the routes served. All
  pass the wallet's `cargo deny` policy.
- RFC 9110, HTTP Semantics: 201 "indicates that the request has been
  fulfilled and has resulted in one or more new resources being created",
  the primary one "identified by either a Location header field in the
  response or ... the target URI" (§15.3.2); 409 "indicates that the
  request could not be completed due to a conflict with the current state
  of the target resource" (§15.5.10); 422: the request's syntax "is
  correct, but it was unable to process the contained instructions"
  (§15.5.21).
- RFC 9457, Problem Details for HTTP APIs, serialized as
  "application/problem+json": "Consumers MUST use the 'type' URI (after
  resolution, if necessary) as the problem type's primary identifier"
  (§3.1.1), and "it is RECOMMENDED that absolute URIs be used in 'type'
  when possible and that when relative URIs are used, they include the
  full path" (§3.1.1); a path on a Unix socket has no host to make it
  absolute. "The 'detail' string, if present, ought to focus on helping
  the client correct the problem, rather than giving debugging
  information. Consumers SHOULD NOT parse the 'detail' member for
  information; extensions are more suitable and less error-prone ways to
  obtain such information" (§3.1.4).
- RFC 7493, I-JSON, §2.2: "An I-JSON sender cannot expect a receiver to
  treat an integer whose absolute value is greater than 9007199254740991
  ... as an exact value", and for exact interchange "it is RECOMMENDED to
  encode them in JSON string values". 21 million bitcoin is 2.1 × 10^18
  msat, over that bound. §4.3: timestamps are "RECOMMENDED" as RFC 3339
  strings, and so are durations; the API gives a duration as whole
  seconds instead, in a field that says so, as its only durations are an
  invoice's expiry and the longest one allowed.
- Server-Sent Events: the HTML Living Standard, "Server-sent events"
  (`text/event-stream`), served over plain HTTP.
- Read 2026-12-13. LDK Server `ba5c446`, on the fork's `wallet-0.3`
  (spec 00, Evidence), puts each network's state in a directory under its
  storage dir named for the network, `storage_dir.join("signet")` and so
  on, and gives LDK Node that directory as `storage_dir_path`, its log and
  macaroons beside it (`ldk-server/src/main.rs:110-156`). Its seed stays
  in the storage dir itself (`main.rs:299`), where the wallet keeps one
  mnemonic per network instead (spec 02).
- Read 2026-12-13, at LDK Node `21aee69`. LDK Node takes
  `Config::storage_dir_path` as given and opens its store at `fs_store`
  under it (`build_with_fs_store`, `src/builder.rs:826-827`), and writes its
  log to `ldk_node.log` there by default (`src/builder.rs:2748`,
  `src/config.rs:134`). It checks a network only when it loads the on-chain
  wallet, against BDK's record (`.check_network(config.network)`,
  `src/builder.rs:1847`).
- Read 2026-12-18, at LDK Node `cc477bc`. `Builder::set_filesystem_logger`
  (`src/builder.rs:629-634`) takes optional path and level overrides,
  defaulting to `<storage_dir_path>/ldk_node.log` at `LogLevel::Debug`
  (`setup_logger`, `src/builder.rs:2828-2856`), and
  `Builder::set_log_facade_logger` (`src/builder.rs:637-640`) routes logs
  to the `log` crate facade instead.
- Read 2026-12-18, at LDK Node `6372e94`. `Node::status`
  (`src/lib.rs:1099-1130`, `NodeStatus` at `3364-3400`) reports
  `is_running`, the last successful Lightning and on-chain wallet sync
  timestamps, and the generation timestamp of the last applied RGS
  snapshot (`latest_rgs_snapshot_timestamp`); `Node::list_peers`
  (`src/lib.rs:3165-3204`) returns known peers with
  `PeerDetails::is_connected`; `NetworkGraph::node_count` (`src/graph.rs:57-59`)
  and `channel_count` (`42-44`) return the graph's node and channel counts
  directly.
- Read 2026-12-18, at LDK Node `cc477bc`. `BackgroundSyncConfig::default`
  sets `onchain_wallet_sync_interval_secs` to
  `DEFAULT_BDK_WALLET_SYNC_INTERVAL_SECS` (80 s, `src/config.rs:30,
  721-729`), `EsploraSyncConfig::default` uses
  `Some(BackgroundSyncConfig::default())` (`src/config.rs:893-905`), and
  `start_tx_based_sync_loop` clamps it with
  `.max(WALLET_SYNC_INTERVAL_MINIMUM_SECS)` (10 s, `src/config.rs:203`,
  `src/chain/mod.rs:455-457`).
- Read 2026-12-13, at LDK Node `21aee69` on rust-lightning `d94367cbb`.
  Neither checks a BOLT11 invoice's currency before sending: LDK Node's
  `Bolt11Payment::send` and `send_using_amount` go to `send_internal`, which
  checks for a duplicate and the amount (`src/payment/bolt11.rs:157-258`,
  267-318), and LDK's `pay_for_bolt11_invoice` checks the amount and routes
  (`lightning/src/ln/outbound_payment.rs:1058-1111`). BOLT 11,
  "Human-Readable Part": the prefix is "`ln` + BIP-0173 currency prefix
  (e.g. `lnbc` for Bitcoin mainnet, `lntb` for Bitcoin testnet, `lntbs` for
  Bitcoin signet, and `lnbcrt` for Bitcoin regtest)", and a writer "MUST
  encode `prefix` using the currency required for successful payment". bkb
  `bkb_lookup_bolt 11`. Inference: an invoice of another network cannot be
  paid on the wallet's, and only the wallet refuses it.

## Open Questions

- **A remote client.** Nothing in the design has one. An integrator's
  service on another machine than the daemon's (spec 00, Motivation) would
  be one. Settled by a surface that needs one, with how it authenticates; a
  macaroon over TCP is the candidate.
- **LDK Node refusing a second node.** The wallet's lock refuses a second
  wallet, not another program running LDK Node on the data dir. The daemon
  runs LDK Node's SQLite store, and a host may run the filesystem store or
  pass another (Start). Settled by a store-level lock upstream (in LDK
  Node's `SqliteStore` and, for filesystem users, lightning-persister's
  `FilesystemStoreV2`).
- **Starting again in one process.** The lock is released only when the
  process ends, so a host cannot start a wallet on the same data dir twice
  in one process, as a mobile surface that stops its node in the background
  may need to. Settled by a release the host calls once the runtime the node
  ran on has shut down (Evidence), when a surface needs one.
- **Reasons LDK Node loses.** The fork reports `Other` for a payment
  replayed after a restart, and for the later parts of a refused multi-part
  payment (spec 00, Evidence on the fork). Settled by the fork's upstream
  pull request.
- **BOLT12 and keysend sends.** Both belong in `/payments`, which they share
  with BOLT11 sends: one lifecycle, and one id type, LDK's `PaymentId`. For
  BOLT11, LDK Node makes that id the payment hash, so `/payments/{id}` keeps
  every path `/payments/{payment_hash}` has. A BOLT12 send's payment hash is
  unknown until the payee's invoice arrives, and LDK Node picks its
  `PaymentId` at random (`src/payment/bolt12/mod.rs:355, 661` at
  `ed9f725`, read 2026-12-04). A keysend's id is the hash of a preimage
  LDK Node draws (`src/payment/spontaneous.rs:62-65`). An offer can also be paid many
  times, so a BOLT12 `POST` needs an `id` the client chooses, as a send on
  chain has, and an LDK Node patch that takes it. rust-lightning's
  `pay_for_offer` already takes the caller's `PaymentId`. Keysend has no
  caller; BOLT12 covers payments without an invoice. Settled when an offers
  path is built.
- **The channel becoming usable again.** LDK Node raises no event when the
  channel with the LSP is usable after a start, so the wait before a send
  or receive polls for it. Settled by an LDK Node event for it.
