# Spec 01: Surfaces

## Motivation

The wallet is a library: the pure core and the node shell around LDK Node (spec
00). A surface wraps it and makes no decisions of its own. On a desktop, a
daemon hosts the library and keeps its node running, and the CLI is a client of
the daemon's API. A mobile app embeds the library in its own process and starts
it on launch or when an LSPS5 notification wakes it (spec 00, Waking a mobile
surface).

Lightning's speed is part of the product, and so is a wallet that is there when
a payment arrives. A node that runs only while a command runs fails at both:

- every send or receive first pays for a node start and the channel's
  reestablishment with the LSP;
- the node stops before the work the command began has settled, so the outcome
  must arrive while the command runs, or it never arrives;
- payments arriving, an LSP that withheld more than it quoted, and later
  LSPS5 requests happen when they happen, not while a command runs.

**Rejected: a node per CLI command.** The reasons above apply. A command that
started the node itself when no daemon runs would bring all of those problems
back as a second path, so that is rejected too.

**LDK Node's payment store keeps why a send failed. The wallet's keeps why an
invoice's payment failed.** LDK Node writes why a send's latest attempt failed
in the write that marks the attempt failed, and a new attempt starts with none
(External evidence). The wallet cannot do that itself: a failure's event names
the invoice and the reason but not the attempt, so one applied late can lay an
earlier attempt's reason over a later one's. An invoice is the other way round.
LDK Node's store has no record for an invoice until a payment to it is
claimable, and none for a first payment refused for its fee (External
evidence). The wallet therefore keeps an invoice's reason in its own records.

**Rejected, until a remote client exists: TCP with a credential.** Every client
in the design runs as the user on the daemon's machine. The mobile app is not a
client: it embeds the library. A TCP port is reachable by every local user, so
it needs a credential the daemon stores and checks, a bearer token or a
macaroon. A Unix socket only the user can open needs none. A macaroon, which
can be narrowed (receive only, a spending cap), is the candidate once a remote
client is designed (Open questions).

**Rejected: the daemon serving a browser.** A page cannot fetch any scheme that
reaches a Unix socket (External evidence), so a page needs TCP. A port on the
daemon would need a credential that the daemon stores, so the rejection of TCP
above applies. `tender web` is a client of the socket that serves the page on
loopback for the life of the command, with credentials that live and die with
that run (The web bridge). It is not the remote client of Open questions, and
it listens on no address but `127.0.0.1`.

**Rejected: an endpoint per command (`receive`, `pay`).** An invoice and a
send each live past the request that made them and are read back later. As
resources each has a path, the request that makes one is a `POST` to its
collection, and its state is a `GET` of that path.

**Rejected: gRPC.** It needs a schema compiler and generated clients for every
surface. HTTP with JSON bodies needs neither, and Server-Sent Events carry the
event stream over plain HTTP. A client needs only an HTTP client that can dial
a Unix socket.

**Rejected: following an LNURL service's redirects.** `bitreq` follows them
itself, without keeping each hop to `https`, and at its limit drops the answer,
so the wallet cannot follow them one by one and check each (External
evidence). A service behind a redirect is given by its final URL.

**Rejected: LDK Node's `UnifiedPayment` for scanned text.** It sends the
payment and does not expose a parse step, so a send through it bypasses the
wallet's own checks and records (Invoices and sends), and its feature needs a
DNS resolver and another revision of the parser below. **Rejected: a parser of
the wallet's own.** BIP 321 names bitcoin-payment-instructions as its reference
implementation (External evidence). The wallet uses it, carries fixes to it in
a fork, and offers those fixes upstream.

Spec 04 specifies storage choices and local locking. Spec 05 specifies remote
VSS single-instance leasing, and spec 06 specifies VSS freshness and rollback
detection.

## Behaviour

### Processes

- One daemon runs the node for a network's directory of a data dir, from
  its start until it is stopped. No CLI command runs a node.
- On SIGINT or SIGTERM the daemon runs a two-phase shutdown and exits. First,
  it sends a drain signal to the Phase 2 post-commit worker and waits for its
  acknowledgement so active background work (splice-in driving, invoice expiry,
  open-send settling and activity reconciliation) pauses while Phase 2 stays
  alive to finish receive finalisations and subscriber broadcasts. Next, it
  cancels and waits for the activity index scan, stops the engine (while Phase
  1 still commits final events into the open Phase 2 channel), drains detached
  writes while racing against fail-stop completion, and finally closes the
  Phase 2 channel through EOF. A signal while it starts stops the node once it
  has started. A second signal while it starts or stops exits at once, which
  counts as a kill (spec 04, Failure modes).
- `Wallet::stop` reports how the event pipeline ended along with its own
  result, because a stop ends the only handle that could read it. It succeeds
  only if Phase 2 acknowledged the drain, the node stopped quiescently, any
  detached writes finished within the stop timeout, and Phase 2 exited cleanly
  through EOF without an unhandled permanent error. If a permanent error ended
  subscribers before or during stop, `Wallet::stop` fails with that error. If
  the node stopped without joining every background task, or Phase 2 failed to
  acknowledge its drain or exit cleanly through EOF, `Wallet::stop` fails with
  `StopError::NotQuiescent`, carrying any permanent event error too. A failure
  of the node's own stop carries any event error too, so neither hides the
  other. Engine producers retry transient Phase 1 failures with backoff until
  the store recovers or the node restarts, and startup repair takes up any
  expiry left unfinished. The daemon writes the failure to stderr and exits 1
  (including for `StopError::NotQuiescent`).
- A call a host has given up on can leave a write running: a receive's buy and
  record, a Lightning send's hand-over to LDK Node and its activity entry, a
  send or fee bump on chain, or a recovery's sweep (spec 02). Each runs on a
  task of its own, because a dropped write of a money record freezes a VSS
  store's money-state gate (spec 06). Once the node has stopped, `Wallet::stop`
  waits for them for at most 10 s (`DETACHED_STOP_WAIT`), longer than the 5 s
  LDK Node gives the LSP to answer a buy (External evidence) and short enough
  that a stalled store cannot hold a stop indefinitely. If any still runs then,
  `Wallet::stop` fails with `StopError::DetachedTasksTimedOut`, which counts
  them and carries the loop's error, if it had one. Those writes go on for as
  long as the runtime does, so an embedder has no signal that they are done
  before it builds again on the same store. The daemon exits, which counts as a
  kill for them (spec 04, Failure modes).
- A daemon that cannot serve, as when another already answers on its
  socket, still stops the wallet it started, then exits 1. If the stop fails
  too, or a second signal quits it, stderr names both errors.
- When the node fail-stops (Failure modes), the daemon writes the cause to
  stderr in one write and exits with code 74, sysexits' `EX_IOERR`, which
  neither an ordinary error (1) nor a panic (101) uses. It does not drain:
  every open connection drops without a response, event streams included, and a
  request admitted just before may answer `503 fail-stopped` or `500
  record-failed` first. The deployment restarts it (spec 04, Failure modes).
- A mobile surface embeds the library and runs its node in the app's process.
  Its own spec covers when it starts and stops.

### The data dir

- The wallet runs on one network, which its configuration names: `regtest` or
  `signet` (spec 00, Boundaries & constraints). Parsing the configuration
  refuses any other name, and the error includes that name. When a surface uses
  a local data dir, the data dir holds a directory for each network a wallet
  has run on, named for it, `<data_dir>/<network>/`, holding `mnemonic` (spec
  02), LDK Node's log (unless configured otherwise), `wallet.lock` and
  `store.mode` (which serialise daemon starts across backends), and, for local
  SQLite, the node's database (spec 04). An embedder passing a mnemonic value,
  a `LogSink` and a remote store needs no data dir or lock file (spec 04,
  Choosing a store). A wallet never opens another network's directory, so a
  node's state is never read on a network it was not made for. LDK Server lays
  its storage dir out the same way. LDK Node takes the directory it is given
  (External evidence).
- Spec 04 specifies where the node's state and the wallet's own records live,
  schema versioning, and the local lock file. Spec 05 specifies the remote
  store lease, and spec 06 specifies VSS freshness.

### The API

- The daemon serves HTTP with JSON bodies on a Unix socket, at the path its
  configuration names, and does not listen anywhere else.
- The socket belongs to the daemon's user alone. That user must own its
  directory, and no one else may have access to it. The daemon creates the
  directory that way when it is missing. When an existing directory does not
  meet these rules, the daemon refuses to start and names it. The socket is
  created with no permission for group or others, and the daemon refuses a
  connection whose peer, by the credentials the system reports, is another
  user. On Linux the directory alone keeps other users out. The socket's mode
  and the peer check still protect the socket on systems where the directory's
  mode does not (External evidence).
- At start the daemon tries its socket's path. If a daemon answers, it refuses
  to start, naming the path. The daemon removes a socket file that nothing
  answers on. Anything else at the path refuses the start, so a mistyped path
  never deletes a file. The daemon does this only once it holds the store's
  single-instance lock (spec 04) or remote lease (spec 05), so a second daemon
  on the same store is refused before it reaches the socket. Daemons of
  different data dirs, stores or networks given one path can both pass it when
  they start together (Failure modes).
- On stopping, the daemon removes its socket file.
- The API is resources, each at its own path, read with `GET` and created with
  `POST` to its collection. Exact request, response, event and problem DTO
  schemas live in `crates/api` and are served at `/openapi.json`:

  | Path | Method | What |
  |---|---|---|
  | `/node` | `GET` | The node's public key (`id`) |
  | `/addresses` | `POST` | A new on-chain address and its QR text (spec 03; Invoices and sends) |
  | `/activity` | `GET` | One page of the activity feed (spec 03, The activity feed; see below) |
  | `/balance` | `GET` | Spendable and pending balance, pending breakdown, `uncounted` flag, sync timestamps, and `close_needs_coins` while a close waits for coins (spec 00, One balance; spec 03, The balance and Closing the channel) |
  | `/channels` | `GET` | The node's channels, excluding any channel whose close is signed or forced |
  | `/channels/{channel_id}/close` | `POST` | Starts a close of the channel, `mode` `cooperative` or `force` (Closing a channel) |
  | `/invoices` | `GET` | One page of invoices, newest first by creation order (`?cursor=`) |
  | `/invoices` | `POST` | Makes an invoice within the liquidity-fee limit; response carries `lsp_fee_msat` (the quote's opening fee, 0 over a channel; spec 00, Liquidity) |
  | `/invoices/{payment_hash}` | `GET` | An invoice, its QR text, state (`open`, `paid`, `expired`), amounts once paid, and latest failure while open |
  | `/lnurl-invoices` | `POST` | Gets a checked invoice from an LNURL-pay service for `amount_msat` or `all: true` (mutually exclusive), without sending (`NewLnurlInvoice` and `LnurlInvoice` in `crates/api`) |
  | `/payments` | `POST` | Sends to a BOLT11 invoice (bare, `lightning:`, or BIP 321 `bitcoin:` URI) within the routing-fee limit, with optional `amount_msat` or `all: true` (mutually exclusive) for amountless invoices |
  | `/payments/estimate-fee` | `POST` | Estimates the routing fee of a `POST /payments` request without sending (Invoices and sends) |
  | `/payments/preflight` | `POST` | Checks a `POST /payments` request without sending (Invoices and sends) |
  | `/payments/{payment_hash}` | `GET` | The send to an invoice, every attempt one resource (`pending`, `succeeded`, `failed`) |
  | `/onchain-payments` | `POST` | Sends on chain to `address` for `amount_msat` (whole satoshis) or `all: true` (mutually exclusive), keyed by client `id` (32 bytes hex), with optional `fee_priority` or `fee_rate_sat_per_kvb`, `below_estimate`, and `send_anyway` (spec 03) |
  | `/onchain-payments/preflight` | `POST` | Checks a `POST /onchain-payments` request without an `id` and without sending: what would arrive, its fee and what would pay it (`OnchainPaymentPreflight` in `crates/api`; spec 03) |
  | `/onchain-payments/preflight-tiers` | `POST` | Prices the send at the low, medium and high priorities from one read of the funds and estimates, without sending (`OnchainPaymentTierPreflight` in `crates/api`; spec 03) |
  | `/onchain-fee-estimates` | `GET` | The wallet's estimate at each priority (`OnchainFeeEstimates` in `crates/api`; spec 03, Fee rate) |
  | `/onchain-payments/{id}` | `GET` | An on-chain send's state (`negotiating`, `confirming`, `confirmed`, `conflicted`, `failed`), fee estimate, and tx details once signed |
  | `/onchain-payments/{id}/bump` | `POST` | Replaces a `confirming` send at `fee_rate_sat_per_kvb` (spec 03), returning `200 OK` (for a direct send, after recording and best-effort broadcast; for a splice-out, the payment refreshed against prior splice rounds while negotiating) |
  | `/recover` | `POST` | Sweeps the outputs of force-closed channels that the seed alone finds (Recovering from the seed) |
  | `/events` | `GET` | The Server-Sent Events stream |
  | `/openapi.json` | `GET` | OpenAPI document generated from the routes served |

- `GET /invoices` orders entries by store creation order, newest first. A state
  change or failure update never moves an entry. Every invoice whose write had
  returned before the client read the first page appears exactly once in a full
  pass. States are read page by page, so two pages can observe different
  moments (a client keeping up subscribes to `/events` first). Clients must not
  sort or deduplicate by `created_at`, which comes from the BOLT11 timestamp
  and disagrees with creation order after a clock step back. Each page holds at
  most 50 entries and may be short or empty while still carrying a non-null
  `next`. Stop when `next` is `null`. `cursor` is opaque
  (`invoices.<lowercase_hex>`); any wrong-prefix, malformed, or store-rejected
  cursor answers `400 /problems/invalid-cursor` (restart from the first page),
  and any unknown, duplicate, or malformed query parameter answers `400
  /problems/malformed-query`. A problem belonging to a single record (corrupt
  invoice record, `InvalidData` value read, `CorruptPaymentRecord`, unrecorded
  claim, non-hash key, listed key reading absent, or `503
  /problems/claim-in-progress`) appears in that entry's `problem` and is logged
  at `warn`, while the rest of the page is served. A page-level failure
  (non-`InvalidData` I/O, store/node outage, clock error, stopping) carries
  `next` once key listing succeeded (`null` on the last page). It omits `next`
  when listing failed or the cursor was invalid. Retry the same cursor first,
  and move to `next` only if it keeps failing, because moving on skips up to 50
  entries.
- `GET /activity` orders `entries` by store creation order, newest first, and
  an update never moves one. It takes one optional `?cursor=`, the opaque
  `next` of a previous page (`activity.<lowercase_hex>`); pages hold at most 50
  entries, may be short or empty with a non-null `next`, and end where `next`
  is `null`. Cursor and query errors are answered as for `/invoices`. The feed
  never repeats what `/balance` answers.
- `crates/api` (`ActivityEntry`, `ActivityKind`, `ActivityCheckpoint`) defines
  the activity entry and checkpoint schemas. Behaviourally: a `finalized` entry
  can still change (a late sweep updates its `channel_close`, and once 32
  `unattributed` entries are unfolded, further drift is added to the newest;
  spec 03). On a `channel_close` entry, `claimed_msat` is signed: what the
  close's transactions brought the wallet net of what they spent of its own. A
  send the node refused as it began moved nothing and has no activity entry; it
  reads failed at `/payments/{payment_hash}`. `checkpoint` is null on every page
  but the last, and on the last while there is neither an opening balance nor a
  folded entry. An activity record that is corrupt,
  unreadable as `InvalidData`, keyed by something that is not an activity id,
  too large to price, or of a send with no payment hash is that item's
  `problem`, a `500` `/problems/activity-unreadable`, with its `id` where the
  key is one, and the rest of the page is served. A page-level failure carries
  `next` as for `/invoices`: a store failure or a corrupt checkpoint is `500`,
  and the wallet stopping is `503`.
- `/channels` gives a channel's details, for a client to show on request and to
  check spec 00's One channel rules against. A client shows only `/balance` as
  the balance. A channel's `spendable_msat` and `receivable_msat` are details
  of that channel, and a client never shows them as a second balance (spec 00,
  One balance).
- `POST /payments/preflight` and `/payments/estimate-fee` create nothing and
  answer `200 OK`. They are a `POST` with a JSON body for two reasons: they
  take the same request `POST /payments` takes, and the text to pay never has
  to fit into a URL, with its length limits and escaping. Both read that text
  as a send does, so text refused as it is read, expiry and the send it repeats
  included, is answered as `POST /payments` answers it. A refusal of the check
  or the estimate has the type and status the same refusal of a send has. An
  estimate that the node fails unexpectedly is `500`
  `/problems/fee-estimate-failed`.
- `POST /payments` with `all: true` sizes a send of everything to an invoice
  that names no amount (spec 03, A send of everything) and makes it, keyed by
  the invoice's payment hash as any other send: a repeat is `409` once one is
  pending or succeeded, whatever the balance is by then. An invoice that names
  an amount is refused. The preflight and the estimate refuse `all` as a
  malformed body.
- `POST /lnurl-invoices` creates and sends nothing and answers `200 OK`
  (Invoices and sends). The caller pays with `POST /payments`, naming the
  answer's `invoice` and `max_routing_fee_msat` and no amount. A service cannot
  be asked through `POST /payments` itself, as each request would get another
  invoice and a repeat after a lost answer would pay twice.
  - A `target` that is no Lightning Address or LNURL, or a body naming both or
    neither of `amount_msat` and `all`, is `400`. A BIP 353 name is `422`.
  - `503`: no usable channel, or the service cannot be reached, does not
    answer in time, answers another status than `2xx`, or refuses.
  - `422`: the service redirects, returns an answer or invoice the wallet does
    not accept, an amount outside what the service takes, or a send of
    everything that cannot be sized. One under the service's minimum names
    `required_balance_msat` where the least balance that would send it fits.
  - No answer carries the cause of a failed connection, which can name the
    address connected to; the daemon writes it to its own log.
- `POST /onchain-payments/preflight` creates nothing and answers `200 OK`. It
  is a `POST` for the same reasons, and takes the fields of
  `POST /onchain-payments` except `id` (`PreflightOnchainPayment` in
  `crates/api`). It reflects the wallet as it is when asked, and the send
  decides again when it is posted (spec 03, Sends on chain). A refusal has the
  type, status and `Location` that the same refusal of a send has, among them
  `409` `/problems/onchain-payment-duplicate` with the earlier send's path
  unless `send_anyway` is true.
- `POST /onchain-payments/preflight-tiers` creates nothing and answers
  `200 OK`. It takes the address, the amount or `all`, and `send_anyway`
  (`PreflightOnchainTiers` in `crates/api`), and no fee field. A priority over
  the limit is still priced and marked `over_limit`. A priority whose send
  would be refused carries the problem that the preflight would answer at that
  rate, in place of an amount and fee. A refusal that does not depend on the
  rate is the request's error.
- `GET /onchain-fee-estimates` answers the estimate at each priority,
  `all_tiers_equal`, and `at_minimum`, which is true when no priority is above
  100 sat/kvB (0.1 sat/vB).
- A `POST` returns without waiting for a payment to settle: `201 Created` and
  the resource, with the new resource's path in `Location` when the API gives
  it a path to read back (`/invoices/{payment_hash}`,
  `/payments/{payment_hash}` and `/onchain-payments/{id}`). `POST /addresses`
  returns `201 Created` and the address with no `Location`, as an address has
  no path to read back. An invoice is returned, open, once it exists. A send is
  returned, pending, once the node has accepted it. A send the wallet refuses,
  because of an expired invoice, no usable channel, or a rule of its own,
  creates nothing and is the request's error. A send the node refuses as it
  begins, for no route within the limit among others, is the request's error
  too, but the node records it failed, so it reads as a failed send that a
  later `POST` tries again (External evidence). A `POST` to `/payments` for an
  invoice whose send has failed tries it again: `200 OK`, the same path, the
  send pending again. One for an invoice whose send is pending or succeeded is
  `409 Conflict`, with the send's path in `Location`, even once that invoice,
  or another BOLT11 in the text, has expired: a client that retries after a
  lost response learns the send it made. The text decides which earlier sends a
  request is answered with. Every BOLT11 that decodes from it counts, whether
  it is in a key, a value, or the fragment, and of any network, not only the
  one the parser picks. A retry therefore still finds its send after an upgrade
  changes which invoice the parser reads first. Text naming another invoice
  whose send is pending or succeeded is refused, even when the invoice it pays
  has no send or a failed one: `409` of type `/problems/other-invoice-sent`,
  with that send's path in `Location`, the invoice the request would pay in
  `payment_hash` and the one sent to in `sent_payment_hash`. Only the invoice
  the text pays is refused for being the wallet's own. Text refused as it is
  read, for anything but expiry, is refused before any send is looked up, with
  no `Location`. Suppose an earlier version of the wallet paid some text that
  this version refuses, such as text whose only invoice is in its fragment. A
  retry of that text gets the refusal, and the send stays readable at
  `/payments/{payment_hash}`, by the hash of the invoice it paid. A send on
  chain works the same way but is keyed by the client's `id`. Two more cases
  are `409`. One is a send that reuses an `id` with a different request. The
  other is a send under another `id` with the same address and amount as an
  open send that may still confirm: it has the earlier send's path in
  `Location`, and is not refused if `send_anyway` is true (spec 03, Sends on
  chain).
- Fields are `snake_case`, and the values of a field with a fixed set of them
  are lowercase strings. Hashes are lowercase hex, as Lightning and Bitcoin
  tools write them. Amounts are integer millisatoshis in fields ending `_msat`,
  written as decimal strings, because a JSON number is exact only to 2^53 and
  an amount in millisatoshis can exceed it (External evidence). The fee rate of
  a send on chain, its estimates and its limit are integer sat/kvB
  (1,000 = 1 sat/vB), in fields ending `_sat_per_kvb`. `/balance` and the
  splice-in holds it reports are whole sat/vB, in fields ending `_sat_per_vb`.
  Times are RFC 3339 strings in UTC (External evidence). A duration is whole
  seconds, in a field ending `_secs`.
- A send may carry its routing-fee limit (spec 00, Fee limits). When the
  request leaves it out, the daemon's configured limit applies, or the
  library's default if none is configured. An invoice request does not carry a
  liquidity-fee limit: the daemon's configured limit, or the library's default,
  applies to every receive. A send on chain may carry a `fee_priority` (`low`,
  `medium` or `high`; `medium` without one) or its own
  `fee_rate_sat_per_kvb`, never both (`400`). A named rate under 100 sat/kvB
  (0.1 sat/vB) is `400` `/problems/fee-rate-too-low`, on a send, its preflight
  and a bump. A send that names no rate is held to the on-chain send fee-rate
  limit, either the daemon's or the library's default. A splice-in, which has
  no request to carry a rate, has a limit of its own, likewise the daemon's or
  the library's (spec 03, Fee rate). The daemon can start without any fee limit configured.
- A force-close carries no fee rate, whether the LSP started it or a
  `POST /channels/{channel_id}/close` did. Its fee-rate limit is
  `--max-close-fee-rate-sat-per-vb` or
  `TENDER_MAX_CLOSE_FEE_RATE_SAT_PER_VB`, 25 sat/vB by default.
  `--no-close-fee-above-limit` or `TENDER_ALLOW_CLOSE_FEE_ABOVE_LIMIT=false`
  keeps a close within that limit even when payments to the wallet are at
  stake (spec 00, Fee limits). The variable takes `true` or `false`, and the
  flag wins over it.
- An error is a Problem Details object (RFC 9457), `application/problem+json`.
  `type` is a path under `/problems/`, one per failure mode (External
  evidence). `title` summarises it. `detail` says what happened and what would
  let the request through. `causes` is the error with every cause it carries,
  outermost first. Further members carry its structured fields, such as the
  limit that refused it. A request the router refuses before any route runs,
  for a path with no resource, a method the resource does not take, or a body
  that is not JSON or does not fit the route, is a Problem Details object too.
- The status says who can fix it: `400` for a request that does not parse or
  whose body or query has the wrong shape (a `bolt11` that does not parse or
  whose payment methods disagree, an invalid list cursor
  `/problems/invalid-cursor`, or an unknown, duplicate, or malformed query
  parameter `/problems/malformed-query`, a send's fee rate under 0.1 sat/vB
  `/problems/fee-rate-too-low`), `413` for a body too large, `415` for
  a body that is not JSON, `404` for a resource that does not exist, `405` for
  a method its resource does not take (a close naming a channel that is not
  open, or an id that is not 64 lowercase hex digits, is a `404`), `409` for a
  request the wallet's state
  refuses (no channel with the LSP yet for a Lightning send, a send already
  pending or succeeded, to the invoice or to another the text names, a send on
  chain's `id` reused for a different request, another open send on chain to
  the same address and amount that may still confirm (unless `send_anyway` is
  true), a bump of a send on chain that is not `confirming`
  (`/problems/onchain-payment-not-confirming`), cannot be bumped
  (`/problems/onchain-payment-not-bumpable`), or already has a splice or bump
  in progress (`/problems/onchain-payment-bump-in-progress`), a send on chain
  or a receive needing inbound while a splice of the wallet's is unlocked, a
  close of a channel that is already closing
  (`/problems/channel-already-closing`), a cooperative close while a splice of
  the channel is unlocked (`/problems/splice-unlocked`), a force-close on a
  store whose freshness is not proven
  (`/problems/store-freshness-unproven`)),
  `422` for one a rule refuses (an amount of zero, an amount over the most a
  send on chain can carry, an on-chain amount that is not whole satoshis, an
  address of another network, an invoice of another network (External
  evidence), or an offer, address or Bark address of one, text to pay holding
  no BOLT11 invoice (a BOLT 12 offer, an address alone, or a method the wallet
  does not support) or a BIP 321 `req-` parameter it does not implement, a fee
  rate too low to replace (`/problems/bump-fee-rate-too-low`, with
  `fee_rate_sat_per_kvb` and `min_fee_rate_sat_per_kvb`), insufficient funds
  for a bump (`/problems/bump-insufficient-funds`, with
  `fee_rate_sat_per_kvb`), or under the estimate without `below_estimate`, an amount named for an
  invoice that names its own or missing for one that names none, a send to an
  invoice the wallet made, a fee over its limit, a receive needing inbound
  whose `our_to_self_delay`, amount or expiry no quote of the LSP's allows or
  serves (spec 00, Failure modes), a Lightning send whose amount is over the
  most its next HTLC can carry, an expired invoice, the node's own refusal of a
  send), `503` while the wallet cannot answer for now (no channel with the LSP
  usable after the wait for it, or none left usable once a receive had waited
  for a splice-in to start, a splice-in still starting after a receive waited
  10 s for it (spec 03, Receives and the splice slot), the LSP out of reach,
  giving no quote, or failing a liquidity request, the node refusing a bump
  (`/problems/bump-refused`), a direct bump while a closed channel has
  unresolved funds (`/problems/channel-unusable`), a send the node refused with
  no snapshot of the network after the RGS server failed to give one or served
  one over the wallet's limit (`/problems/no-snapshot`, whose `reason` separates
  `unavailable` from `bound_exceeded`; spec 00, Routing), a cooperative close
  while the LSP is offline
  (`/problems/peer-disconnected`), while the channel has a monitor update or
  HTLC events pending (`/problems/channel-busy`), or while a buy or the start
  of a splice keeps the splice slot (`/problems/splice-starting`), the wallet
  stopping, its node fail-stopped), and `500` for a failure of the wallet's
  own, such as a close the node could not make
  (`/problems/channel-close-failed`), its node's payment store failing to
  read, or failing as a send begins, before LDK has it, or its parser of text
  to pay breaking what the wallet relies on. LDK Node returns the same error
  for an LSPS2 request that timed out and for one the LSP refused, so both are
  `503` (External evidence).
- Why a payment failed, on an invoice, a send or an event, is an object
  (`crates/api::Failure`) whose `reason` names it, with its own fields. An LSP
  that withheld more than it quoted is its own `reason`, with the fee withheld
  and the fee quoted, so a client can raise it apart from the rest.
- `/events` is a stream of Server-Sent Events: every wallet event, to every
  client connected, in the order the wallet saw them. Event type names and
  payloads live in `crates/api` (`EVENT_NAMES` and event DTOs; spec 03,
  Events). Every event's data except `lagged` names the resource it is about by
  path; `channel_closed` also carries `channel_id` and `closing_type`, the
  type the close actually took (spec 03, Closing the channel), and
  `splice_in_held` also carries `held` as it was when the hold began or,
  after a restart, at the first decision that holds it (spec 03, Events).
- An event says that something changed. The API's reads say what a payment or
  invoice is now. A client subscribes before it reads, so a change between the
  two still reaches it. Events are not replayed to a client that connects
  later.
- An event can reach a client more than once in four cases: crash windows, a
  failing `payment_store` write, a one-time upgrade or post-downgrade
  migration, and a `splice_in_held` raised again after a restart for coins
  still held. That repeat reaches only a client that is subscribed when it is
  sent. This can happen when the LSP reconnects late and the first decision
  after the reconnect holds the coins. That decision waits for the next
  trigger, such as a new block or a deposit, because a reconnect is not a
  trigger. A client that subscribes after the send reads the hold from
  `/balance` (spec 03, Events). On a clean restart LDK Node does not re-emit
  `PaymentReceived` once `claim_id` is persisted in `emitted_claim_ids` on the
  payment record (External evidence). Engine producers deliver each event
  directly to Tender's `EventSink` before advancing their own durable state and
  release the returned `EventCommit` only after that engine state commits (spec
  04, Atomicity, startup repair and crash recovery). On upgrade from an older
  build, startup performs a one-shot drain of any legacy `("", "", "events")`
  key before `Node::start()` with no client subscribed. Delivery remains
  at-least-once. A crash between Phase 1's durable write and LDK Node
  committing `emitted_claim_ids` (or BDK's changeset), or before
  `ChannelManager` persists, replays the event on the next start. During a
  sustained `payment_store` write failure, LDK Node reuses the retained
  `EventCommit` per process rather than calling `EventSink::on_event` again,
  emitting at most one copy per process. Upgrading from a pre-`emitted_claim_ids`
  binary (or returning from a downgrade that dropped the odd TLV) emits one
  migration copy on first load while a monitor still holds the preimage. The
  wallet does not drop a repeat: without an acknowledgement from the client it
  cannot know which event arrived. `onchain_payment_bump_failed` is emitted only
  live
  (never on startup replay), only for a bump id recorded in `bump_splices`
  whose round is unsigned or dead, and only while the send still reads as
  `confirming`. It carries the `bump_id` it is about. On ordinary reads an
  on-chain payment's `bump_id` is the latest splice fee bump recorded at the
  send, whereas only a successful `bump_onchain` handover response establishes
  the active bump id to follow: it refreshes and persists newly signed splice
  rounds against the full splice set, returns terminal states directly, and
  queries the prior splice ids (excluding the new bump id) whenever the full
  view is still confirming so an earlier round signing before handover neither
  masks the new bump nor disagrees with subsequent reads, while the new bump
  signing before refresh still reads as bumped. A client waiting for one bump
  ignores another's failure. A client re-reads the resource an event names, and
  never counts an event as money.
- For embedded surfaces, the library provides boxed async followers for
  on-chain sends (`Wallet::follow_onchain`) and fee bumps
  (`Wallet::follow_bump`). `follow_onchain` subscribes before its first read
  and follows until the send signs or fails; `follow_bump` takes a
  pre-subscribed `Subscription`, the handover `OnchainPayment` and the
  confirming `prior_txid` read before bumping, using the handover's confirming
  txid as baseline when `bump_id` is set and `prior_txid` otherwise, and
  preserving the failure reason after a matching `OnchainPaymentBumpFailed`
  both if reading fails (`ReadAfterBumpFailed`) and if the send is missing
  (`MissingAfterBumpFailed`). Both accept an optional `repoll` interval that
  re-reads without dropping the subscription, and both perform an unconditional
  final read after the event loop ends. Fail-stop leaves a negotiating direct
  send unsettled and does not end the event loop, so hosts installing a
  fail-stop handler must race followers against fail-stop; if a direct send
  signs while its record write fails (`SignedUnrecorded`), no confirming event
  fires immediately, so hosts that need bounded convergence pass a `repoll`
  interval.
- A client too slow to keep up with the stream is told it fell behind, by
  an event of type `lagged`, and disconnected. It reconnects and reads
  again.

### Closing a channel

- `POST /channels/{channel_id}/close` with `{"mode": "cooperative"}` or
  `{"mode": "force"}` starts a close (spec 03, Closing the channel) and
  answers `200` once the node has accepted it, not once the channel is closed.
  The answer names the channel, the LSP and the mode asked for. An unknown
  field is refused.
- `channel_closed` on `/events` says how the channel closed. It is not replayed
  after a restart, so a client also reads `/channels` and `/activity`.
- `tender close [--channel <id>] [--force --yes]` closes cooperatively unless
  `--force` is given, which needs `--yes`; either alone is refused before the
  daemon is asked. Without `--channel` it takes the only channel, and refuses
  to choose between several.
- It subscribes to `/events` before it asks, then follows until
  `channel_closed` names the channel. After a lag or a lost stream it reads
  `/channels`, and once the channel is gone, the feed for how it closed.
- A cooperative close of a channel already closing is not an error: the CLI
  follows it, and says that `--force --yes` is the way out if the LSP does not
  return. Ctrl-C stops the CLI only.
- It prints how the channel actually closed, a cooperative request that ended
  as a force-close included, then the balance, with the deposit a waiting close
  needs.

### Recovering from the seed

- `POST /recover` runs a recovery (spec 02, Recovering force-closed channels
  from the seed). Both fields are optional: `fee_rate_sat_per_vb`, which is
  above zero, and `dry_run`, false by default. An unknown field is refused.
- The answer comes once the recovery ends, which can take ten minutes. It
  lists the sweeps this call broadcast, those of earlier calls still
  unconfirmed and, for a dry run, what would be swept (including eligible
  replacements at a named rate, per spec 02), each with the amount swept and
  the fee (DTO shapes in `crates/api`). It counts the outputs found, those too
  small to spend and those unconfirmed, with their amount.
- An estimate over the send limit answers `422`, naming the daemon's limit and
  the CLI's `--fee-rate`. A rate under the floor answers `422` too. A failed
  broadcast or wallet record names the sweep's txid, and asking again is safe.
- A stop waits for the request in flight, as for any request, unless a second
  signal quits the daemon.
- `tender web` does not forward it.
- `tender recover [--fee-rate <sat/vB>] [--dry-run]` prints each sweep, what is
  waiting for a confirmation and what was left as too small. When it finds
  nothing, it says that only channels the LSP has force-closed can be swept.

### Invoices and sends

- An invoice is open from when the wallet makes it until it is paid or it
  expires. Those are the only two ways it ends. It expires once LDK can no
  longer claim a payment to it, four hours past the expiry the invoice states
  (External evidence), so neither end state can later change to the other.
  `expires_at` is the invoice's own expiry, the one a payer's wallet keeps to.
- A payment to an open invoice that is failed back leaves the invoice open,
  because the payer can retry. Each such failure is an event naming why, as LDK
  Node reports it: one of its own refusals, or LDK's (spec 00, External
  evidence on the fork, which also says where it reports `Other` instead). An
  LSP that withheld more than it quoted is that event with the fee withheld and
  the fee quoted, the counterparty check of spec 00.
- When an open invoice expires, the wallet raises an event for it, from its own
  clock. LDK does not raise one. The wallet sleeps to the next deadline, at
  most 60 s at a time, reading its wall clock on each wake: a monotonic timer
  does not run while the machine is suspended, so an event is late by at most
  that after a suspend. An invoice that expired while the daemon was down does
  not raise an event. A read of it says it expired.
- The wallet reports, with each invoice it makes, the most the LSP may withhold
  from its payment. That is the LSP's opening fee, and bLIP-52 has the LSP
  forward at least the payment less it. It is the fee the wallet checked
  against the liquidity-fee limit when it bought the quote, or zero over a
  channel. A payment from which the LSP withheld more is failed back, as above.
  Only the response that makes the invoice carries it.
- The wallet records each invoice it makes, with the reason its latest payment
  was failed back, which a read shows only while the invoice is open; a payment
  received drops it. The wallet does not record a failure for a payment hash it
  did not make an invoice for, and a record holds one reason at most, so a
  payer cannot grow what the wallet keeps.
- An invoice's QR text is the BIP 321 URI `bitcoin:?lightning=` followed by its
  `bolt11`, the text the API serves, in uppercase (External evidence), which a
  send of this library reads back. BOLT 11 and BIP 173 ask for uppercase in a
  QR code, because only uppercase fits its alphanumeric mode. The scheme and
  the key stay lowercase. BIP 321 has a reader accept either in any case, but
  Android matches a scheme case-sensitively (External evidence), so a wallet
  the system opens for `bitcoin` would not open on `BITCOIN:` (inference). The
  key sits in a byte segment with `bitcoin:?` and `=`, where uppercasing it
  saves nothing (inference: as a segment of its own its 9 characters cost 50
  bits and a header against 72 bits as bytes, and splitting the bytes adds a
  second header).
- An on-chain address's QR text is the BIP 321 URI `bitcoin:` followed by the
  address, in uppercase if it is segwit (bech32 or bech32m) and unchanged if it
  is base58, whose letters mean different digits in either case (External
  evidence). The scheme stays lowercase, as in an invoice's URI.
- A send takes the text a payer scanned or pasted, and the library parses it to
  the BOLT11 invoice it pays: the invoice bare, behind `lightning:`, or as
  `lightning=` in a BIP 321 `bitcoin:` URI, with or without an on-chain address
  beside it (External evidence). Surrounding whitespace is trimmed, and case is
  ignored wherever BIP 321 and bech32 allow it, because a QR code's
  alphanumeric mode writes it all in uppercase. A `bitcoin:` URI ends at its
  first `#`, because RFC 3986 ends a query there, so nothing in its fragment is
  a method. A parameter's key is read with its percent-escaped unreserved
  characters decoded, so `%61mount` is `amount`, and a key holding a character
  BIP 321's grammar does not allow there, such as whitespace, a control
  character or one outside ASCII, refuses the whole text. Every method in the
  text is validated: one that does not parse or is of another network refuses
  the whole text. So does a `req-` parameter the wallet does not implement,
  including `req-label`, `req-message`, and `req-pop`. So do methods that
  disagree on the amount. Lightning amounts (BOLT11 and BOLT 12) must be equal
  to the millisatoshi, as must two Cashu requests' in `sat` or `msat`. Any two
  amounts in the text may differ by at most 100 sat, the parser's
  `MAX_AMOUNT_DIFFERENCE` (External evidence): this covers `amount=`, with or
  without an address, and each method's amount. An address with no `amount=`
  takes the invoice's amount. The exception is `amount=` beside an invoice with
  its own on-chain fallbacks, which must equal the invoice's amount rounded up
  to whole satoshis. A method with no amount beside one with an amount, or
  beside `amount=`, refuses the text too. So does a Cashu request with an
  amount in another unit, which the parser cannot compare, beside a method with
  an amount or none, or beside `amount=`. So does any BOLT11 in it that has
  expired, which the wallet checks itself. Only then is the first BOLT11 taken.
  Text with no BOLT11 is refused, naming why in this order: a BOLT 12 offer,
  then an on-chain address, then another method (Bark, Cashu, LNURL, or a BIP
  353 or Lightning Address name). A send does not resolve names or LNURL, so
  parsing never reaches the network. In a `bitcoin:` URI an LNURL is never a
  method. `lightning=` holds a BOLT11 (BIP 321), so an LNURL there is a
  malformed invoice, with or without an address beside it. An LNURL in an
  optional parameter that does not hold a method, such as `label`, `message` or
  `lnurl`, is ignored. The wallet does not open proof-of-payment callbacks, so
  it also ignores a single optional `pop` with a valid value. Each refusal names
  the text it acted on, and one of another network also names what it found.
- The library also reads scanned text as a destination
  (`Wallet::parse_destination`), which is a BOLT11, an on-chain address or an
  LNURL-pay target, checking expired BOLT11 retry sets against the wallet's
  sends just as `Wallet::parse_invoice` does. It is a target only if the whole
  trimmed text, bare or behind `lightning:`, is a Lightning Address (LUD-16) or
  a bech32 `lnurl1...` (LUD-01); `Wallet::parse_lnurl_target` parses and checks
  a target against the wallet's network directly. Recognising one does not reach
  the network, and `POST /payments` still refuses it, so a send's text stays
  BOLT11 only.
  - An address is read in any ASCII case and lowercased. Its name holds only
    `a-z`, `0-9`, `-`, `_`, `.` and `+`, and is not `.` or `..`, which would
    change the path requested. `@domain` means `_@domain`. The domain is a
    host name or IPv4 address, with an optional port. A BIP 353 name, written
    with a bitcoin sign (U+20BF) in front, is not a Lightning Address: it is
    refused as a BIP 353 name. An `lnurl1...` whose URL the wallet would not
    request is refused as a malformed LNURL, saying why.
  - Every URL the wallet would request, the LNURL's and the callback's, is
    `https`, has no credentials or fragment and does not name an onion
    service. On regtest alone it may be `http` to `127.0.0.1` or `localhost`,
    and an address at either is requested that way.
  - A service's first answer is accepted only with tag `payRequest`, a
    `minSendable` above zero and at most `maxSendable`, a non-empty
    `text/plain` description and no mandatory `payerData` field (LUD-18). The
    callback may be on another host.
  - The callback's `pr` is accepted only as a bare BOLT11 of the wallet's
    network, unexpired, naming exactly the amount asked for. A description
    hash, where it has one, must be the SHA-256 of the `metadata` string as
    sent; an invoice with no hash is accepted (External evidence).
- The library asks a service in two steps, and neither sends anything: it
  resolves a target to what the service takes, then prepares an invoice for an
  amount the service takes, or for everything (spec 03, A send of everything).
  A prepared send is its BOLT11, the amount and the routing-fee limit. The
  caller keeps the BOLT11 and sends it as any other, so a send repeated after a
  lost answer is refused as a duplicate (below).
  - Each of these calls has 15 s for all its requests. A caller that
    drops it cancels them.
  - A redirect of any kind is refused. An answer's body is at most 256 KiB, its
    headers 16 KiB and its status line 1 KiB.
  - An answer of `{"status":"ERROR"}` is the service's refusal under any HTTP
    status (LUD-01), and its reason is kept, without control characters, to
    256 characters. Any other answer outside `2xx` is an error naming the
    status.
  - Where a Lightning Address's first request gets no answer or answers
    `404`, the error says the name may be a BIP 353 or BOLT 12 one, which the
    wallet cannot pay yet.
- A send is pending until it succeeds or fails, and pending again when a failed
  send is tried again. LDK Node records why its latest attempt failed with the
  failure, as LDK gave it. It records no reason where LDK gave none, as for an
  attempt the node released at a restart. A read takes the send's amount and
  its reason from that one record, so it never pairs one attempt's amount with
  another's reason, and an event that lands after a retry changes nothing a
  read shows. A send the wallet refuses before the node has it is the request's
  error and leaves no record. A send the node refuses as LDK takes it is the
  request's error too, and LDK Node also records it failed, with the reason LDK
  gives the same condition later (no route, an expired invoice) or none, and
  raises `payment_failed`.
- LDK Node records each attempt at a send before LDK sees it, so a send to an
  invoice whose send is pending or succeeded is refused, across restarts and
  while LDK still tracks it, and a failed send is tried again as a new attempt
  (spec 00, External evidence). If a send settles twice, the payee holds both
  payments, and only the payee can return one (External evidence). Failure
  modes lists what can still cause this.
- A payment-store call on a send's path whose outcome is unknown, a write that
  returned an error or one abandoned before it completed, fail-stops the node.
  It refuses every send with `503 fail-stopped`, naming the call, then stops
  itself, receiving included. Only a new start recovers. A send whose store
  failed before LDK had it answers `500 record-failed`, with nothing in flight.
  A fail-stopped node answers `503` before it looks up a text's sends, so a
  text repeating a pending send does not get a `409`.
- A surface can check a send before the payer confirms it, by the library or by
  `/payments/preflight` and `/payments/estimate-fee` (The API).
  `Wallet::preflight_send` answers without waiting for the channel, syncing a
  snapshot or recording anything. It makes a send's checks of the network,
  earlier sends, the amount, expiry, the channel and the most one payment can
  carry, in the send's order, so a repeated send is named before its expiry or
  amount. A channel that is not usable yet does not cause a refusal. An invoice
  with no amount can be preflighted before the payer types one. With an amount
  and a usable channel, it says whether the amount fits that most with its
  whole routing-fee limit, or only without it. The answer is advisory: the send
  checks everything again.
- `Wallet::estimate_routing_fee` runs the router once, as the send's first
  route would be found, over the snapshot applied, the invoice's route hints
  and the usable channels, under the routing-fee limit the send would have. It
  does not send a probe, reserve funds, record anything, or sync. It answers
  the route's fee, or that no channel is usable, or that no route was found. It
  reports the case where no snapshot was applied separately. It does not check
  expiry or earlier sends. The preflight does those checks (except that reading
  the text already refuses an expired one, The API). The send may pay a
  different fee, or find no route, because the graph, the scorer, and liquidity
  change.
- CLI `receive` prints the invoice and the most the LSP may withhold from its
  payment, then follows the stream until the invoice is paid or expires,
  printing each failed payment. Like the library (below), it ends as expired on
  `invoice_expired` if its read still says open. CLI `pay` follows its send
  until it settles. For a send to an address, it follows until the transaction
  is broadcast or the send fails (spec 03, The CLI). A `pay` answered with the
  send the wallet already made to the invoice reads it at once, because no
  event is replayed for a send that has ended, and follows it while it is
  pending. A `pay` answered with a send to another invoice its text names stops
  there, naming both. CLI `pay` to a Lightning Address or LNURL takes an amount
  or `--all`, asks `/lnurl-invoices`, and prints the invoice on stderr before
  it posts it to `/payments`. A failure after that names the invoice: `tender
  pay <invoice>` repeats that send at most once, where the address would get a
  new invoice. `--all` also pays an invoice that names no amount. CLI `pay` to
  an address takes `--fee-priority
  <low|medium|high>` or `--fee-rate <sat/vB>`, never both, with up to three
  decimals. CLI `bump <id> <sat/vB>` takes the same decimal rate. It
  subscribes to `/events` and reads the send before posting `/onchain-payments/{id}/bump`. On a direct bump
  or fast splice bump, it prints the replacement and exits `0`. On an
  asynchronous splice bump, it waits on `/events` for a new `txid`, a terminal
  state, or `onchain_payment_bump_failed` naming the `bump_id` the `POST`
  answered with; where either lacks one (an older daemon), the send's path
  decides. It re-reads on `lagged` or stream
  end and exits non-zero if nothing changed, so it does not keep waiting on an
  ended or lagged stream. It still waits on an open stream until the bump
  settles or the user presses Ctrl-C. On an ambiguous transport error after it
  sends the request, it reads the send and does not re-post. Ctrl-C stops the
  CLI following. The invoice stays open and the send or bump goes on.
- The library follows an invoice or a send to its end for a surface that embeds
  it, as the CLI does over the event stream. It subscribes before its first
  read, and reads again after each event that may have ended it, after missing
  events and once the event loop ends, so a read decides the end. A payment
  that has still not ended then fails, naming why the loop ended. The one end
  an event decides is an invoice's expiry: after `invoice_expired` it reads
  once more, and if that read still says open, which happens after the clock
  has stepped back, it ends as expired, because the wallet no longer watches
  that deadline. A payment failed back to the invoice while it follows is
  passed to the caller, and the invoice stays open.

### The web bridge

- `tender web` serves a web page of the wallet, and the part of the API the
  page uses, for the life of the command. Bare, it reads and receives; with
  `--allow-send` it also forwards a send (over Lightning or on chain), a
  Lightning send's preflight and fee estimate, and an on-chain send's fee
  estimates, preflights and bump, and a channel close,
  and says on stderr at the start that its codes open sessions that can send
  or close its channel.
  It is a client of the daemon's socket, as every CLI command is. The daemon
  does not serve anything else and does not hold a credential (Motivation). It
  starts whether or not the daemon runs.
- It listens on `127.0.0.1` alone, at the port it is given or one the
  system picks, and speaks HTTP/1.1 only. A port that is taken refuses the
  start, naming it. Port 80 is refused: a browser leaves the default port
  out of `Origin` and `Host` (External evidence), which the bridge checks.
- Every local user can reach the port, so the bridge admits no API request
  without a credential of the run. Each credential is 32 bytes from the
  operating system's CSPRNG, written on the wire as 64 lowercase hex
  digits, held only in the bridge's memory, and compared in constant time
  with every one of its kind. Where a credential keys an HMAC, the key is
  its 32 bytes, not its hex.
  - **A code.** The bridge prints two lines on stdout, the address
    `http://127.0.0.1:<port>/` and `Code: <hex>`, with the code's number on
    stderr, at the start and each time Enter is pressed in its terminal. With
    16 unused codes live, Enter prints neither, and stderr says to wait for one
    to expire. The code is entered in a form on the page, which a page without
    a session shows, and is never part of a URL: a URL a user opens is an
    argument of the opener and the browser, which other local users can read in
    `/proc/<pid>/cmdline`, and stays in the browser's history. The page takes
    the entry without its surrounding whitespace, clears the field, and posts
    to `POST /session` the SHA-256 of the ASCII bytes `tender-web/id`, a zero
    byte, its own origin, `http://127.0.0.1:<port>`, a zero byte and the code's
    32 bytes, as 64 lowercase hex digits, never the code itself. The bridge
    holds only the id of its own origin, so an id sent by a page at another
    port does not open a session, whether it is sent there or relayed. The
    bridge answers with a session token, a response key and `can_send`, whether
    the run was given `--allow-send`, signed under the code (below). The page
    takes a session only from an answer that verifies, so a process that holds
    the port without the code or a live bridge's answer cannot give it one.
  - A code opens one session, once, within 60 s of being printed. The bridge
    forgets a code not used by then. The bridge prints each session it opens,
    naming the code's number. A code presented again, at any age, closes the
    session it opened, and the bridge says so, as OAuth revokes what a code
    used twice issued (External evidence). The page says a code was already
    used only when that answer verifies under the code. It shows any other
    answer, apart from a session, as a code that is not live.
  - **A session token**, kept in the page's session storage, which is per
    origin (External evidence), and sent as `Authorization: Bearer` on each
    request, until the command ends or its code is presented again. It is not a
    cookie: cookies are not isolated by port (External evidence), so a server
    on another loopback port would receive one.
  - **An event ticket**, taken with the token from
    `POST /api/events/ticket` and used once within 30 s in the query of
    `/api/events`, as `EventSource` cannot send a header (External evidence).
  - **A response key**, returned with the token and never sent again. A
    browser cannot tell the bridge from another process that holds its
    port after the command ends; the key can.
- The exchange and every API request the page makes, but the event
  stream, carry `Tender-Nonce`, 16 random bytes as 32 lowercase hex
  digits. `Tender-Mac` is the HMAC-SHA256 of the 16 nonce bytes, the status
  as two bytes big-endian, and the body, as 64 lowercase hex digits.
  - Signed under the session's key: every answer to an API request that
    passed the credential and nonce checks below.
  - Signed under the code: the exchange's `200` and its `401` for a code
    already used.
  - Unsigned: every other answer. That includes each refusal up to and
    including the nonce check, every other `401`, every other refusal of an
    exchange, the page's files and the event stream.

  The page reads a whole body and verifies it before it parses anything, and
  does not act on a response that fails to verify, except by ending its session
  (below). An event is only a cue to read again, and the page reads what it
  names through a signed response.
- Before anything reaches the daemon, the bridge checks a request in this
  order and refuses it at the first check it fails, each refusal with its
  own type under `/problems/web-`:
  - a request line that is not HTTP/1.1 with a path as its target (`400`);
  - a `Host` other than `127.0.0.1:<port>`, which a rebound name sends
    (`403`);
  - an `Origin`, when present, other than `http://127.0.0.1:<port>`
    (`403`);
  - a method other than `GET` or `HEAD` without `Origin`, which a browser
    always sends on one (External evidence; `403`);
  - a `Sec-Fetch-Site`, when present, other than `same-origin`, except
    `none` on `GET /` with `Sec-Fetch-Mode: navigate` (`403`);
  - `OPTIONS`, so no preflight passes (`405`);
  - a route it does not serve (`404`, or `405` for a method): it serves the
    page's files, `POST /session`, `POST /api/events/ticket` and the routes
    it forwards (below), with a query only on `/api/events`, which takes
    only its one `ticket` parameter, and on `/api/activity`, which takes
    only one non-empty `cursor` parameter;
  - an API request with no live credential, which on the event stream is a
    ticket that is missing, malformed or not live (`401`);
  - on the exchange or an API request other than the event stream, a
    `Tender-Nonce` that is missing or not 32 lowercase hex digits (`400`);
  - a body that is not JSON where a route takes one (`415`), or any body
    where it takes none (`400`);
  - a body over 64 KiB (`413`);
  - a path parameter that is not 64 lowercase hex digits (`400`);
  - on the exchange, a body that does not parse, has no `id`, or whose
    `id` is not 64 lowercase hex digits (`400`), before any code is looked
    up.

  The HTTP parser drops a fragment from the target before these checks, so
  `/api/node#x` is checked as `/api/node`. An HTTP/1.1 target cannot include a
  fragment, and a browser does not send one (External evidence).

  `Host`, `Origin`, `Sec-Fetch-Site`, `Authorization`, `Tender-Nonce` and
  `Content-Type` each appear at most once; a second one is refused at its
  header's check. An exchange that passes every check is answered `200`
  with a session, or `401` for a code already used or not held. Every
  `401` carries `WWW-Authenticate: Bearer realm="tender-web"` (External
  evidence). A body that ends before it is whole is a `400`, one not whole
  within 30 s a `408`, and a failure of the bridge's own, such as no random
  bytes from the operating system, a `500`, each of a type of its own and
  signed when the request passed the credential and nonce checks.

  These rules hold for a request the HTTP parser reads. A request it cannot
  read gets the parser's bare `400`, `414` or `431`, without the headers below.
  An HTTP/2 preface gets no answer. In both cases the connection closes
  (External evidence).
- It forwards only these, to the daemon's routes of the same path without
  `/api`: `GET /api/activity`, `/api/node`, `/api/balance`,
  `/api/channels`, `/api/invoices/{payment_hash}`,
  `/api/onchain-payments/{id}`, `/api/payments/{payment_hash}` and
  `/api/events`; `POST /api/invoices` and `/api/addresses`; and, only with
  `--allow-send`, `GET /api/onchain-fee-estimates` and
  `POST /api/lnurl-invoices`, `/api/onchain-payments`,
  `/api/onchain-payments/preflight`,
  `/api/onchain-payments/preflight-tiers`,
  `/api/onchain-payments/{id}/bump`, `/api/payments`,
  `/api/payments/preflight`, `/api/payments/estimate-fee` and
  `/api/channels/{channel_id}/close`. Each of these
  `POST`s takes a JSON body under a session's token and a nonce. Without
  `--allow-send` the bridge answers their paths as paths it does not serve
  (`404`, and `OPTIONS` gets `405` with an empty `Allow`), never with a
  `405` that names `POST`. It never forwards `/openapi.json`.
  - It sends the method, the path, the `cursor` of `/api/activity` as it came,
    `Host: tenderd`, an `Accept` of its own for the route, and the body with
    its `Content-Type` where the route takes one. It sends no other header.
  - It returns the status, `Content-Type` and body. A `Location` is moved under
    `/api`, or dropped where it names no route the bridge forwards. A body over
    1 MiB is not returned: `502`, of a type of its own. An informational
    status, which does not end a request, is answered as a failure once the
    request was sent (below).
  - It answers the event stream once the daemon has, so a page that reads
    after its stream opens has subscribed first (The API).
  - It answers a failure to reach the daemon with a `502` and never drops the
    page's connection for one. There are two types. One, naming the socket, is
    for when it could not connect and sent nothing. The other is for when the
    request was sent, because the daemon may have acted on it. On the event
    stream that `502` is unsigned, like every answer there, and the page learns
    why from its next read.
- Every response the bridge writes carries a content security policy that
  allows only the bridge's own scripts, styles, images and connections, and
  allows no base, no form target and no framing. It names `frame-ancestors`,
  because that directive does not fall back to `default-src` (External
  evidence). It also carries `X-Frame-Options: DENY`,
  `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`,
  `Cache-Control: no-store` and same-origin opener and resource policies. No
  response lets another origin read it.
- The page is a client of the API, as the CLI is:
  - It converts every body into types that cannot hold an invalid value,
    and says when one breaks the API's contract.
  - It builds no markup from the API's text.
  - It draws an invoice's `qr` as a QR code of two segments, bytes for
    `bitcoin:?lightning=` and alphanumeric for the invoice, because the
    alphanumeric set holds the uppercase invoice but not `?` or `=` (External
    evidence).
  - It draws a new address's `qr` as a QR code beside the address, its
    segments chosen by bit cost.
  - It reads again what an event names, and reads everything each time
    its stream opens, its window regains focus or Refresh is pressed.
  - It lists the activity feed a page at a time, older pages on request. Any
    event, and each of those, reads the feed again from its first page, because
    an event does not name the entries it changes. Entries the user expanded
    stay expanded.
  - It holds its event stream only while it is visible, as a browser
    limits its connections to one server (External evidence).
  - It keeps `can_send` with its session, and does not offer a send or a
    close where it is false. The bridge's refusals enforce the limit. What the
    page offers does not.

  It knows the event names of the `tender` it was built with, so another
  event of a newer daemon reaches it only through those reads.
- While the balance reports the coins a waiting close needs (spec 03, Closing
  the channel), the balance and channels pages say so, whether or not the
  session can send. Where the unconfirmed coins reach the least deposit, the
  page says the close waits for them to confirm. Otherwise it names the least
  and recommended deposit and any unconfirmed amount, and links to the deposit
  address.
- The channels page offers a close of each channel where the session can send,
  collapsed, beside a link to sending on chain, which keeps the channel open.
  - A cooperative close is confirmed in a second step. A channel already
    closing is not offered one.
  - A force-close is behind a further disclosure and an acknowledgement that
    the funds are timelocked and the broadcast may need on-chain coins.
  - A read never replaces an open confirmation, its acknowledgement or a close
    in flight.
  - A `200`, or a cooperative close answered
    `/problems/channel-already-closing`, is followed until `channel_closed`
    names the channel. Once a followed channel is no longer in `/channels`, as
    after a lag or a reopened stream, the page reads the feed for how it
    closed. A cooperative request that ended otherwise is said to have.
  - The close may have started after a `502` of a sent request or an answer
    the page cannot read. The page says so and never posts it again by
    itself.
  - A cooperative close refused because the LSP is offline or a splice is
    unlocked or starting points at the force-close and never starts one.
- The page's Lightning send form takes a BOLT 11 invoice (or `bitcoin:` URI
  carrying one), a Lightning Address (including `@domain`), or an `lnurl1...`
  string, and refuses `₿` BIP 353 addresses at entry until BOLT 12 sends land.
  - A Lightning Address or `lnurl1...` moves to an amount step (whole satoshis
    or Send all), fetches a checked invoice through `POST /api/lnurl-invoices`,
    preflights it with `POST /api/payments/preflight` and estimates its fee
    with `POST /api/payments/estimate-fee`, shows the fetched invoice, any
    recipient description labelled as untrusted text, and any send-all clamp
    notice, and posts the fetched invoice once to `POST /api/payments`. After
    an ambiguous failure (`web-daemon-failed` or an unreadable success), the
    confirmation disables both Pay and Back, warns that starting over with the
    Lightning Address could pay twice, and expands the fetched BOLT 11 invoice
    to copy before leaving or reloading.
  - An amountless BOLT 11 invoice offers whole satoshis or Send all on its
    amount step; Send all confirms directly with the spendable headroom and
    routing-fee limit and posts `all: true` to `POST /api/payments` without
    calling `/preflight` or `/estimate-fee`.
- The page sends on chain from a form apart from its Lightning send: an
  address and an amount in whole sats or everything. It checks the form with
  `POST /api/onchain-payments/preflight-tiers` and posts only from a
  confirmation of that answer: what would arrive, the fee and its rate,
  whether the channel or on-chain coins pay, and for everything, any coins
  left out (spec 03, Sends on chain). The send decides again, so these can
  differ from what is sent.
  - The confirmation offers the three speeds, each with its fee and rate, and
    starts at `medium`, or `low` where `medium` is over the limit or refused,
    or none. A speed over the limit cannot be chosen. Where the three rates are
    equal, one sentence replaces them.
  - A custom rate, at least 0.1 sat/vB with up to three decimals, is checked
    with `POST /api/onchain-payments/preflight` before it can be sent.
  - A splice-out's confirmation says that larger Lightning receives, another
    send on chain and new deposits wait until it confirms, and below `medium`
    that it can take a day.
  - The page of a send below 1 sat/vB says to bump it while it is
    `confirming`, and to retry at 1 sat/vB or more where it failed
    `counterparty_aborted`.
  - The page mints the send's `id` for a confirmation, a new one each time the
    fee is chosen again, and never posts the send again by itself. The fee
    cannot be chosen again while the send may exist or its `id` conflicts.
  - `send_anyway` and `below_estimate` are not on the form. The page offers
    each only after the refusal it answers, a
    `/problems/onchain-payment-duplicate` or a
    `/problems/fee-rate-below-estimate`, and keeps `send_anyway` once chosen,
    and `below_estimate` for as long as its rate is chosen. An edit of the form
    withdraws an offer not yet taken. A `send_anyway` offered by the send, not
    the check, takes one new `id`, which every later retry reuses.
  - On `/problems/onchain-payment-id-conflict` the page takes a new `id` only
    after a read shows that the send under the old one has `failed`.
  - The send may exist after any answer to the `POST` that is neither a
    success it can read nor one of the refusals named here. The page then
    links the send, retries only under the same `id`, and disables Back and
    the switch to the Lightning send. A `409` of
    `/problems/onchain-payment-duplicate` or `/problems/splice-unlocked`, a
    `422`, a `503` of `/problems/channel-unusable`, or a read that shows the
    send `failed` ends that. A `400`, a `409` of
    `/problems/onchain-payment-exists` or
    `/problems/onchain-payment-id-conflict`, a `502` that sent nothing and a
    `503` of `/problems/splice-starting` leave it as it was, because none of
    them proves that an earlier attempt did not make the send.
  - Back and the switch are also disabled while a `POST` is in flight.
- The page of a send on chain offers a fee bump while the send is
  `confirming`, where the session can send. It takes a rate of at least
  0.1 sat/vB with up to three decimals and leaves the minimum for a
  replacement to the daemon.
  - On a press the page reads the send, to learn the `txid` the bump sets out
    to replace. It posts nothing if that read fails or the send is no longer
    `confirming`. It posts once, never again by itself, and reads the send
    again after a `200`. Where the `200` carries a new `bump_id` (different from
    any `bump_id` shown before the press) and a `confirming` state, the page
    uses that `200` response's `txid` as the baseline to replace, so an earlier
    splice round signing between the pre-bump read and the `POST` neither masks
    the new bump nor leaves the shown send stale; direct bumps, terminal
    handovers and older daemons without a new `bump_id` keep the pre-bump `txid`
    as baseline.
  - The bump is over once a read shows another `txid`, or a send that is
    `confirmed`, `conflicted` or `failed`. An
    `onchain_payment_bump_failed` event for the send with the `bump_id` of the
    `200` also ends it, including one that arrives before the read after the
    `200` finishes. Until then a `200` leaves the bump negotiating, and the
    button disabled.
  - The outcome is unknown if the read after a `200` fails and the `200` itself
    does not already show the bump over, or if events may have been missed since
    the press (`lagged`, or the stream opening again) and a read does not show
    the bump over. A refresh the user asks for, or one on window focus, does not
    make it unknown.
  - The outcome of the `POST` itself is unknown unless its answer is a `200`
    or a refusal that proves no bump started: a `400`, a `409` other than
    `/problems/onchain-payment-bump-in-progress`, a `422`, a `502` that sent
    nothing, or a `503` of `/problems/bump-refused`,
    `/problems/channel-unusable`, `/problems/lsp-unavailable`,
    `/problems/onchain-payment-busy` or `/problems/splice-starting`. A bump
    already in progress stays unknown so that the page still shows its
    failure.
  - While the outcome is unknown the button is enabled. A bump replaces the
    send's own transaction, so another press cannot pay twice, and a splice
    bump still running refuses a second one (spec 03, Sends on chain).
  - While the `POST` has not named the bump, the page reads the send again
    before it judges a failure event: the event ends the wait if its `bump_id`
    is the one the send now shows. The `bump_id` the send showed before the
    press never does, except after a bump refused as already in progress. An
    event or send without a `bump_id` comes from an older daemon, and the
    send's path decides.
  - A press while the outcome is unknown may post nothing, or be refused.
    Neither shows that the earlier bump is over, so its outcome stays unknown
    until a read or an `onchain_payment_bump_failed` event ends it. Such an
    event that arrives during the press ends it too, and the page says the
    bump failed.
- A page whose bridge is gone ends its session for good. When a request
  cannot reach the bridge, its answer is unsigned or fails the key, it is
  answered `401`, the event ticket's request included, or its read of
  `/api/node` after a stream failure gets an answer the rule below does
  not retry, the page:
  - drops its token and key;
  - closes its stream;
  - removes every address, invoice and QR code it showed;
  - says to press Enter in `tender web` for a new code, or to run it
    again and open the address it prints, and shows the code form;
  - and makes no further request.

  A read answered with either `502` for the daemon is retried every second, and
  once it succeeds the page reads everything again, as events are not replayed.
  A read of a path already being retried joins that read, so a daemon that is
  down costs one request a second, and the bridge one line on stderr. Every
  other `502`, and either one on a `POST`, is shown and not retried. After the
  "sent" type on a `POST`, the page says the request may have been made. After
  its stream fails, the page reads `/api/node` before it takes a ticket. On a
  `200` it takes one, waiting a second first when the stream never opened. On a
  `502` for the daemon it waits a second and reads again. Any other answer ends
  its session.
- Every local user can also hold the bridge's connections, so it bounds
  them:
  - A request's head must arrive within 30 s, or its connection closes,
    and then its body within 30 s, or it is answered `408`. A page sends
    each request whole at once.
  - It serves at most 64 connections at once. Past them it answers a
    connection `503`, of a type of its own, without reading it, and closes
    it. A browser limits its connections to one server (External evidence), so
    64 leaves room for several browsers. A page answered so has its answer
    unsigned, or gets none, and ends its session (above), so a process
    that holds the 64 costs the page its session; a new code opens another
    once a connection frees.
  - It relays at most 16 event streams at once, and answers another
    `503`, of a type of its own. A page holds one while it is visible.
- On SIGINT or SIGTERM the bridge ends every event stream and exits without
  waiting on a client. stdin closing, or stdout failing, ends only its reading
  of Enter. If you run it in the background of an interactive shell, it is
  stopped on its first read of the terminal, and the page's requests hang. Run
  it in the foreground or with stdin from `/dev/null`.
- Runs are independent, each with its own port and credentials. Each tab
  takes a code. A tab the browser copies session storage into shares that
  session (External evidence).
- stdout holds only the address and codes. stderr holds the `--allow-send`
  startup warning when set, the codes' numbers, the sessions opened and closed,
  and errors, which name the operation, the method, the path without its query,
  and the cause. Apart from the code's own line, nothing the bridge prints or
  reports as an error holds a credential. A refusal does not print anything. A
  client without a credential can cause some events at will: a connection or a
  stream past its limit, or an exchange whose body fails. The bridge reports
  each of these once a run, so no process can scroll the codes away.

### Start

- Spec 04 specifies store selection, store features, `LogSink` and local
  locking (spec 05 covers remote VSS leasing, and spec 06 covers freshness).
  The daemon offers SQLite (default) or VSS; an embedder passes an owned
  single-session `PaginatedKVStore + BatchKVStore` (re-exported by
  `tender-node` alongside `BatchKVStoreSync`, `BatchOp`, and `MAX_BATCH_OPS`)
  and an explicit `LogSink` through `Wallet::start_with_store`.
- Both starts take the host's fail-stop handler, armed from the build. The node
  calls it once, in the thread whose payment-store call or write of the
  wallet's lock records (spec 03, Failure modes) had an unknown outcome, before
  that thread logs, possibly holding a payment lock or the lock on the wallet's
  lock records, or in a `Drop`. It must return or exit the process, and must
  not call into the wallet. A handler that blocks keeps the node from stopping.
  A panic in it is caught, and the node stops itself as if it had returned,
  unless that thread is already unwinding, when the process aborts. The library
  never exits on its own. `Wallet::stop` waits for the wallet's event loop to
  finish its current event, cancels and waits for the activity index scan (up
  to 2 s), runs the node's async stop sequence (up to 5 s for cancellable
  tasks, 5 s per non-cancellable background task, 30 s for the background
  processor, and 30 s for persister tasks), and on a healthy stop waits up to
  10 s for writes that `Wallet` calls left running (Processes). Once the node
  has fail-stopped (before `Wallet::stop`, during the stop sequence, or during
  the detached-write drain), `Wallet::stop` skips any remaining detached-write
  wait and lease release, awaits the node's fail-stop task to completion
  (provided the host's fail-stop handler returned without blocking), and
  answers `StopError::Node` with `NotRunning` carrying whether the fail-stop
  task completed quiescently (`StopError::is_quiescent`).
- The library's `aws-lc-rs` feature, on by default, gives LDK Node its
  rustls provider. A host that turns it off installs a provider before
  the start, or LDK Node refuses the build (External evidence).
- When started on a local data dir, LDK Node writes its log by default to
  `ldk_node.log` in `<data_dir>/<network>/` at `Debug` level (External
  evidence). The library's settings let a host route LDK Node's logs to the
  `log` facade, or to another file path and log level, instead;
  `Wallet::start_with_store` requires an explicit `LogSink` and does not take a
  data dir (spec 04, Choosing a store).
- The daemon serves the API once its node has started. A send or receive made
  before the channel with the LSP is reestablished waits for the channel up to
  a bound, then is refused (spec 00, Failure modes).
- A balance is read from the running node. Its chain view is kept current by
  LDK Node's background sync, not by the read (External evidence). The
  library's settings let a host override the background sync interval of the
  Lightning wallet (default LDK Node's 30 s) and of the on-chain wallet
  (default LDK Node's 80 s), each at least LDK Node's 10 s minimum (External
  evidence).
- The library also reports a snapshot of the node's runtime state for
  surfaces that display diagnostics: whether the node is running, whether
  its peer connection to the LSP is live, its network graph's node and
  channel counts, the last successful sync times of its Lightning and
  on-chain wallets, the generation timestamp of the last applied RGS
  snapshot (each null until synced or applied; External evidence), and
  `rgs_sync` (the `RgsSyncStatus` outcome of the most recent RGS attempt,
  spec 00, Routing).
- A balance says how current it is: `synced_at` is the older of the node's
  Lightning and on-chain wallets' last successful syncs, because the balance is
  missing any close or confirmation that either wallet has not seen. It is null
  until both have synced. A failed background sync appears only in LDK Node's
  log. It does not reach a caller, an event or a status. LDK Node also keeps
  these times across restarts (External evidence), so `synced_at` is how a
  client learns the view is old. It says when the chain source last answered,
  not whether the chain source is itself behind the chain's tip. A client with
  an age setting warns when `synced_at` is null or older than the age the user
  sets. The CLI's age is 300 s unless set, which is longer than three missed
  on-chain syncs. The daemon and the CLI share a host, so its age is read on
  the clock that timed the sync. The balance also gives each wallet's own time,
  null until it has synced, so a client can say which of the two is behind. The
  web page (The web bridge) has no age setting: it shows the balance as of
  `synced_at`, with each wallet's time beside it, and a null time as not yet
  synced.

## Failure modes

The table in spec 04, Failure modes, covers store, lock and crash-recovery
failures. Spec 05, Failure modes, covers remote VSS lease failures, and spec
06, Failure modes, covers rollback and freshness failures.

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| The daemon is not running | The CLI refuses each command, naming the socket it tried | Unaffected; nothing moved |
| The answer to a `tender pay` of a Lightning Address or LNURL is lost | The error names the invoice already printed; `tender pay` of that invoice follows the send or makes it, and never a second one. Paying the address again is another send | The payee's if the send settled, else the wallet's |
| A process of another user connects to the socket | The daemon refuses the connection | Unaffected; nothing moved |
| The socket's directory is open to other users | The daemon refuses to start, naming the directory | Unaffected; nothing moved |
| The CLI stops following (Ctrl-C, a closed terminal) | Nothing in the daemon changes: the invoice stays open, the send goes on | Unaffected |
| The daemon restarts | Events in between are not replayed. A clean restart does not re-emit `invoice_paid` once `emitted_claim_ids` is persisted. An event whose engine state did not commit before a crash or during a failing `payment_store` write (or a one-time upgrade/downgrade migration while a monitor still holds the preimage) can still replay on the next start. The CLI reads state again | Unaffected |
| The chain source is unreachable when the daemon starts | The daemon refuses to start, naming LDK Node's error: `Node::start` asks it for fee rates and syncs the Lightning wallet from it first (External evidence) | Unaffected; nothing moved |
| The chain source stops answering a running daemon | The balance answers from the node's last chain view, `synced_at` says when that view is from, and each wallet's own time says which sync stopped. The CLI warns once `synced_at` is older than the age the user sets. The node sees a close that the LSP tells it about over their connection. It does not see any other close, or any confirmation, until the chain source answers | The wallet's while the outage is shorter than the `to_self_delay` the wallet set the LSP. Past it, a revoked commitment the LSP broadcast can go unpunished, and what it took becomes the LSP's (External evidence) |
| A balance is read just after the daemon starts | The Lightning wallet syncs as the node starts; until the on-chain wallet's first background sync ends, the balance is the on-chain view the node last persisted, and `synced_at` and `onchain_synced_at` are from the run before, or null on a node's first start. The CLI warns if `synced_at` is older than the age the user sets, or null | Unaffected |
| Two daemons of different stores or networks, given one socket path, start together | One of them can replace the other's socket file, and the CLI reaches only the daemon that bound last. When the other stops, it removes that socket file, and neither is reachable | Unaffected; each daemon has its own store |
| A send to an invoice, offer or address of another network | Refused with `422` before the node sees it, naming what it found (an invoice's currency as BOLT 11's prefix gives it, `tbs` of `lntbs`; an offer's chains; the address; whether a Bark address is of mainnet) and the wallet's network | Unaffected; nothing moved |
| A client of `POST /recover` goes away | The recovery goes on; asking again waits its turn and reports the sweeps still unconfirmed | Unaffected |
| A client falls behind the event stream | It is told so and disconnected. It reconnects and reads again | Unaffected |
| A send whose record an older version lost, once LDK has pruned its payment | If it succeeded, the balance dropped and no send shows. A retry begins a new send. While LDK still tracks the payment, the retry is refused, or the send recorded succeeded if LDK lists it fulfilled. A send refused as a duplicate at its hand-off whose reservation then fails to clear can reach this case at a later start | If it succeeded, the payee's. A retry that settles pays the payee twice, and only the payee can return the second (External evidence) |
| A failed record an older version wrote over a succeeded send, once LDK has pruned its payment | A retry begins a new attempt | If it settles, the payee holds both payments (External evidence) |
| A pending record an older version left, whose success it consumed | The send shows pending forever. A retry is a `409` to it and `tender pay` following it never ends. A new invoice, with a new hash, recovers | Unaffected by the record: the payee has what settled |
| A build on schema `6` or older stopped with a send's failure still queued, and the send's record has no attempt number | The send reads failed with no reason. A retry begins a new attempt as usual | The wallet's; nothing settled |
| A send whose payment hash is unknown, as a BOLT 12 send's is until the payee's invoice arrives, is in the activity feed | Its entry is a `problem` of type `/problems/activity-unreadable` with its `id`, and the rest of the page is served. The feed never shows its `PaymentId` as a hash. Once the hash is known the entry reads as any send's | As for any send |
| A permanent event error occurs in Phase 1 or Phase 2 (spec 04, Failure modes) | Subscriber channels close independently so `/events` answers `503`, while Phase 2 stays alive and inbound receives keep claiming, updating invoices and finalising activity rows (trade-off: live SSE updates stop until restart so receives are never halted by an unrelated corrupt record). The daemon keeps serving reads and receives until a signal stops it, then names the error on stderr and exits 1 | Unaffected |
| The node fail-stops (a payment-store call on a send's path, or a write of the wallet's lock records, had an unknown outcome; spec 03) | Every send answers `503 fail-stopped`, then the daemon exits 74 (Processes) and every connection drops without a response. A dropped `POST` does not say whether its send reached LDK, so the client reads it after the restart, and a retry finds its record. The restart recovers. A persistent fault crash-loops until the store is fixed (spec 04, Failure modes) | A send LDK never received: the wallet's, with nothing sent. One that settled: the payee's, even if its success failed to record. One unresolved: in its HTLC until it resolves after the restart. A refund awaiting its invoice: the wallet's, until the restarted node fails it again |
| A send's rollback write fails as LDK refuses it | The node fail-stops (row above). The restart releases the reservation, or finds the send failed, and a client reads it failed. A failed event publish after the write instead answers `500 record-failed` with the send recorded failed. After a panic in the send that the request catches instead, the node runs on, and a retry is a `409` to the stranded reservation until the next start | The wallet's; nothing was sent |
| A store that breaks spec 04's host clause loses, after the restart, a write a fail-stop left visible | A lost failure write leaves a send pending forever with nothing in LDK, as for an older version's pending record. A lost success repair returns the send to failed, so a retry once LDK has pruned it pays again. On SQLite this is an assumption, not demonstrated (spec 04, External evidence) | A lost reservation: the wallet's, nothing sent. A second payment: the payee's |
| A follower read a send pending just before its rollback's event publish failed | It misses the change until its next event or resubscription. A follower that reads after a later attempt began sees that attempt | Unaffected |
| A restart releases an attempt whose failure LDK had queued but not delivered | Its failure is applied at startup, before any client subscribes, with no reason. LDK may deliver its own failure after the start, with its reason, which a read then shows. Neither is promised | The wallet's; nothing settled |
| A page of another origin sends a request to `tender web` | Refused (`403`, `401` or `405`) before the daemon sees it | Unaffected; nothing moved |
| Another local user connects to `tender web`'s port | It is served the page's files; every API request is refused, because it holds no code | Unaffected; nothing moved |
| Another local user reads the command lines of the user's processes | They hold the page's address at most, never a code | Unaffected; nothing moved |
| Another local user reads a code from the user's terminal or a captured stdout, and uses it first | Its session reads the balance, channels and events and makes invoices and addresses, all of them the wallet's (and, with `--allow-send`, can send and close the channel), until the user's page presents the code or the command ends. The terminal names the session it opened; the user's page says the code was already used, and presenting it closes that session | Unaffected without `--allow-send`; with `--allow-send`, that user can send all the wallet can send or close the channel until the session closes |
| A spent code is presented again: entered in a second tab, or by anyone who read it from scrollback or a captured stdout | The session it opened is closed and its page cleared. The terminal names it, and Enter prints a new code. Whoever saw a spent code can do this for as long as the command runs | Unaffected; nothing moved |
| A code is entered 60 s or more after it was printed, unused | The page says the code is not live; Enter in `tender web` prints another | Unaffected; nothing moved |
| `tender web` stops while a page is open | The page ends its session, clears what it showed and says to run `tender web` again. The daemon goes on | Unaffected |
| A tab of a `tender web` that has stopped is reloaded, or its address opened in a new tab, while another local user's process holds its port | That process serves the page and receives any code entered there, so a live run's code gives it that run's session; any address or invoice that page, or a tab sharing its session, shows is that process's. Only the page at an address a running `tender web` printed is the wallet's | A payment to what those pages showed is that user's. Where the live run was given `--allow-send`, that user can send all the wallet can send |
| A code of a new run is entered in a tab left open from a stopped one, whose port another local user's process holds | The tab binds its id to its own origin, so the new run refuses the id that process receives and relays, and it gets no session. The page says the code is not live, or `tender web` does not answer. A page that process served itself, as in the row above, is not the wallet's and takes the code itself | Unaffected; nothing moved |
| The daemon restarts while a page is open | A read gets `502` and is retried every second, then the page reads everything again. A `POST` in flight is not retried, and the page says it may have been made. Events in between are not replayed | Unaffected |
| The daemon is not running while `tender web` is | The page shows `502` naming the socket, and retries its reads | Unaffected; nothing moved |
| A send, preflight, estimate, bump or close reaches `tender web` run without `--allow-send` | `404`, and the daemon sees nothing | Unaffected; nothing moved |
| The daemon's answer to a forwarded send is lost or not whole | `502` of type `/problems/web-daemon-failed`, signed: the send may have been made. Posting the invoice again answers `409` with its path if it is pending or succeeded | With the user, or with the payee once the send succeeds |
| The browser tab reloads, navigates away, or the `tender web` session ends while a Lightning Address or LNURL send is in flight | The daemon may still settle the payment, and the page no longer holds the fetched invoice unless copied from confirmation. Check the activity feed or `tender payments` before paying the address again; re-entering the address fetches a new invoice | With the user, or with the payee if the send settled (and twice if the address is paid again without checking) |
| The port given to `tender web` is taken | `tender web` refuses to start, naming the port | Unaffected; nothing moved |

## Boundaries & constraints

The library owns the node, the event loop and every payment decision. The
daemon owns the process, its configuration, its signals and the API listener.
The CLI owns parsing commands, calling the API and rendering what comes back.
`tender web` owns its loopback listener, its credentials, and what it forwards
(The web bridge). Neither the bridge nor its page decides a payment.

The wallet's records of invoices, Lightning payments, splice-ins and sends on
chain live in the node's store under primary namespace `tender` (spec 04). A
restore does not need any of them (spec 02, Recovery from the mnemonic alone).

The daemon's configuration names the network, the store backend (SQLite or VSS,
spec 04), its data dir, and the VSS endpoint when using VSS, the chain source,
the LSP, overrides of LDK's room for a new network graph, of the Lightning and
on-chain wallets' sync intervals and of the defaults of the liquidity-fee,
routing-fee and on-chain fee-rate limits, of the close fee-rate limit and its
exception, and of the splice-in fee share, and the API socket's path. It comes from flags,
and an environment variable can set each one instead. The daemon does not read
a configuration file. A service manager can set flags or variables, and each
value parses into the library's own type.
The network has no default: a wallet runs on the network it is told to, and
`init`, `restore` and `show-seed` take it too (spec 02). The socket's path
defaults to `tender/<network>/tenderd.sock` under `XDG_RUNTIME_DIR`, a
directory that is the user's alone, so daemons of two networks have two
sockets. If neither a path nor that variable is set, the daemon refuses to start
(External evidence). The CLI needs only the socket's path: the one it is given,
or else the network's default under `XDG_RUNTIME_DIR`. A CLI that is not given
a path therefore refuses the command unless it has both a network and that
variable. `tender web` also takes the port it listens on, by default one the
system picks, and `--allow-send` (off by default).

The API can spend the wallet's funds. A client that can open the socket is
trusted with everything the API does, as the user. The API never returns
the seed or other key material.

Hard constraints:

- Clients do not poll: a client waits on the event stream.
- Only the daemon's own user reaches the API. Through `tender web`, only a
  holder of a code it printed, used within 60 s of printing, reaches the API,
  and can send or close the channel only where `tender web` was given
  `--allow-send`. A session that can send is bounded by the wallet's balance
  and no smaller amount.
- Amounts on the API are integer millisatoshis, never floats (AGENTS.md).

## External evidence

Evidence on LDK Node's stores, SQLite and the lock is in spec 04, External
evidence; VSS leasing is in spec 05, External evidence; VSS versioning and
freshness are in spec 06, External evidence.

### rust-lightning

All at fork `1e8a300cc`, checked 2027-01-01.

- **Inbound claim window** (Bitcoin Core `6b83576` checked 2026-11-19): LDK
  claims a payment to an invoice it made until
  `highest_seen_timestamp + invoice_expiry_delta_secs as u64 + 7200`, adding
  two hours as a buffer (`calculate_absolute_expiry`,
  `lightning/src/ln/inbound_payment.rs:271-279`). `highest_seen_timestamp` is
  the latest block-header time seen, and Bitcoin Core accepts a block
  timestamped up to `MAX_FUTURE_BLOCK_TIME` (2 h) ahead of its clock.
  Inference: no payment is claimed later than four hours past the invoice's
  stated expiry, provided header-time skew at creation plus sync lag at arrival
  do not exceed two hours and the host clock does not jump past the deadline.
- **Network validation**: `pay_for_bolt11_invoice` rejects wrong-network
  invoices as `UnsupportedChain` before amount or route checks
  (`lightning/src/ln/outbound_payment.rs:1087-1090`), but
  `is_valid_for_network` treats simnet as valid on regtest
  (`lightning-invoice/src/lib.rs:1649-1655`). Inference: the wallet keeps its
  own network check so simnet is rejected on regtest and the found currency is
  named.
- **Preimage replay on startup**: `ChannelManager::read` re-queues
  `Event::PaymentClaimed` while a `ChannelMonitor` still stores the payment
  preimage (`lightning/src/ln/channelmanager.rs:21759-21800`,
  `queue_payment_claimed_event` at `:21795`), pruned by
  `ChannelMonitorImpl::provide_secret`
  (`lightning/src/chain/channelmonitor.rs:3588-3616`) once the HTLC leaves
  current and previous holder commitments and unrevoked counterparty
  commitments.
- **Outbound pruning and expiry**: LDK keeps a succeeded payment with no HTLC
  left for seven timer ticks and prunes it on the eighth
  (`lightning/src/ln/outbound_payment.rs:59, 2549-2551`), and drops an
  abandoned one once no parts remain (`:2695-2708`). Until then, a send to its
  ID is refused as a duplicate. Inbound expiry fails an HTLC only once its
  expiry is before the latest block timestamp
  (`lightning/src/ln/inbound_payment.rs:498-501`, lagging wall time per
  `lightning/src/ln/channelmanager.rs:3040`), while outbound refuses past
  wall-clock expiry (`lightning/src/ln/outbound_payment.rs:1707-1713`).

### LDK Node

Wallet-engine references below are in `crates/ldk-engine` (extracted from
`amackillop/ldk-node` `6d3123f`, checked 2027-01-01).

- **BOLT11 sends and failure reasons**: a BOLT11 send takes the payment hash as
  its `PaymentId`; pending or succeeded records return `DuplicatePayment`, and
  immediate LDK refusals record `Failed` and return `PaymentSendingFailed` or
  `RouteNotFound` (`send_internal`,
  `crates/ldk-engine/src/payment/bolt11.rs:191-310`, `DuplicatePayment` at
  `:285`, `RouteNotFound` via `refused_hand_off` at `:300` and
  `crates/ldk-engine/src/payment/reservation.rs:299-314`). `send_internal` maps
  `UnsupportedChain` to `Error::InvalidNetwork` after checking duplicates
  (`crates/ldk-engine/src/payment/bolt11.rs:299`). Upstream `PaymentDetails`
  has no failure-reason field (`crates/ldk-engine/src/payment/store.rs:69-99`);
  `tender-ldk-engine` stores the failure reason beside the attempt, outside
  `PaymentDetails`: a new attempt starts with none (`new_attempt`,
  `crates/ldk-engine/src/payment/store.rs:168-175`), rollback (`roll_back`,
  `:664-696`) and attempt-bound LDK failures
  (`crates/ldk-engine/src/event.rs:2914-2960`) write the reason atomically with
  the failure, `Node::payment_record` reads details and failure together
  (`crates/ldk-engine/src/lib.rs:3857`), and legacy failed records without
  an attempt carry `FailureProvenance::Legacy`
  (`crates/ldk-engine/src/payment/store.rs:402`).
- **Inbound BOLT11 records and claims**: `receive_inner` creates no payment
  record (`crates/ldk-engine/src/payment/bolt11.rs:114-141`). A record is
  created only when a payment is claimable (`LdkEvent::PaymentClaimable`,
  `crates/ldk-engine/src/event.rs:2074-2490`), after unknown-TLV (`:2101`) and
  skimmed-fee (`:2196-2235`) checks, with the amount net of the LSP's withheld
  fee. An arriving payment carries its preimage in
  `PaymentPurpose::Bolt11InvoicePayment` (`:2361-2403`), so claiming needs no
  wallet record. `PaymentClaimable` claims again with the stored preimage on a
  `Succeeded` record or any `Spontaneous` record (`:2128-2150`). Inference: the
  wallet must store open invoices and first-attempt failure reasons itself, and
  a duplicate payment that settles is kept by an LDK Node payee.
- **Claim event deduplication**: `PaymentStore` persists
  `emitted_claim_ids: Vec<PaymentId>` at fork-private odd TLV `1_000_001`
  (`crates/ldk-engine/src/payment/store.rs:141, 212, 236, 304`). Under
  `payment_hash_index.lock_claim` (shared with `Node::remove_payment`,
  `crates/ldk-engine/src/lib.rs:4012`, which Tender does not call; removing a
  payment while a monitor still holds its preimage would let LDK Node replay it
  on the next start), `PaymentClaimed` (`crates/ldk-engine/src/event.rs`) skips
  delivery when an `Inbound` record already contains `claim_id`, calls
  `EventSink::on_event` unlocked once per claim (retaining the returned
  `EventCommit` in `pending_claim_commits` so a retry after a failed
  `payment_store` write reuses it without duplicate delivery), revalidates the
  `payment_hashes` barrier under `lock_claim` and commits it in one batch with
  the payment's `Succeeded` and `emitted_claim_ids`, and still completes
  those engine writes when `EventSink::on_event` returns a permanent error so
  the paid invoice continues to read as paid.
- **LSPS2 client and LSP quotes**: both timed-out and LSP-refused LSPS2
  requests return `Error::LiquidityRequestFailed`
  (`crates/ldk-engine/src/liquidity/client/lsps2/mod.rs:87-106, 467, 583,
  792`). Quote negotiation retries timeouts and bLIP-52 error 201 up to 3 times
  (`LEASE_NEGOTIATION_MAX_ATTEMPTS`, `:78, 126-127`), each with a 5 s timeout
  (`LIQUIDITY_REQUEST_TIMEOUT_SECS`, `crates/ldk-engine/src/liquidity/mod.rs:44`).
  The client accepts only quotes valid for the invoice's expiry plus 10 minutes
  (`LEASE_EXPIRY_MARGIN_SECS`, `mod.rs:147, 155-185`) and the 5 s timeout; the
  LSP's LDK Node quotes 48 hours ahead (`LSPS2_GETINFO_REQUEST_EXPIRY`,
  `src/liquidity/service/lsps2.rs:48` at `ed9f725`, checked 2026-11-26).
- **Entropy redaction and TLS provider**: `NodeEntropy` formats as
  `NODE ENTROPY` in `Display` and `Debug`
  (`crates/ldk-engine/src/entropy.rs:86-96`). With `aws-lc-rs` off and no
  rustls `CryptoProvider` installed, building fails with
  `BuildError::TlsCryptoProviderMissing`
  (`crates/ldk-engine/src/builder.rs:261, 1084, 2137`).
- **Storage dir, logging, sync and status**: `tender-ldk-engine` uses
  `Config::storage_dir_path` as given and checks the network when loading BDK
  (`.check_network(config.network)`,
  `crates/ldk-engine/src/builder.rs:1319, 1436`). Logging defaults to
  `<storage_dir_path>/ldk_node.log` at `LogLevel::Debug`
  (`Builder::set_filesystem_logger`, `crates/ldk-engine/src/builder.rs:695,
  2183`; `Builder::set_log_facade_logger`, `:708`). `EsploraSyncConfig::default`
  enables `BackgroundSyncConfig::default()` (Lightning every 30 s, on-chain
  every 80 s: `crates/ldk-engine/src/config.rs:30-31, 645-653`; clamped to at
  least 10 s: `WALLET_SYNC_INTERVAL_MINIMUM_SECS`, `:197`, and
  `crates/ldk-engine/src/chain/mod.rs:283-306`). `Node::start` blocks on
  fee-rate update, zero-fee-commitment support check, and Lightning wallet sync
  (`initialize_wallets`, `crates/ldk-engine/src/chain/mod.rs:198-230`, called
  at `crates/ldk-engine/src/lib.rs:468-476`), failing the start if any fails,
  but not on-chain sync; the background loop drops sync errors after logging
  them (`crates/ldk-engine/src/chain/mod.rs:318-325`,
  `crates/ldk-engine/src/chain/esplora.rs:242-250, 439-448`). A sync that
  succeeds sets the wallet's timestamp in `NodeStatus`
  (`crates/ldk-engine/src/chain/esplora.rs:231-238, 426-436`), documented as
  `None` until the wallet has synced
  (`crates/ldk-engine/src/lib.rs:4224-4248`), and persists them across restarts
  (`crates/ldk-engine/src/io/utils.rs:518`,
  `crates/ldk-engine/src/builder.rs:1159`). Because `tokio::time::interval`'s
  first tick fires immediately (tokio 1.54.1, `src/time/interval.rs:8-9`), a
  fresh start serves the last persisted on-chain view until that first sync
  finishes. `Node::status`, `Node::list_peers`, `NetworkGraph::node_count` and
  `channel_count` expose runtime diagnostics
  (`crates/ldk-engine/src/lib.rs:1086, 3815`;
  `crates/ldk-engine/src/graph.rs:39, 64`).

### LDK Server

- **Per-network storage layout** (checked 2026-12-13, `ba5c446` on
  `wallet-0.3`): places each network's state in `<storage_dir>/<network>/` and
  passes that path as LDK Node's `storage_dir_path`, keeping its seed in
  `<storage_dir>` (`ldk-server/src/main.rs:110-156, 299`), whereas Tender keeps
  one mnemonic per network (spec 02).

### bitcoin-payment-instructions

- **Crate and fork** (checked 2026-12-20 and 2026-12-21): `0.9.0-rc1`
  (crates.io, MIT OR Apache-2.0), whose `src/` equals Forgejo
  (`git.rust-bitcoin.org/rust-bitcoin/bitcoin-payment-instructions`) `main` at
  `9761188`, named as BIP 321's reference implementation (bkb
  `bkb_lookup_bip 321`). Tender pins fork `wallet-0.3` at `50562a8` (spec 00,
  External evidence), carrying thirteen patches over `9761188`:
  - `0913f94`: gives an amountless on-chain address beside a fixed-amount
    BOLT11 the invoice's amount rounded up to whole satoshis (BIP 321 appendix
    example).
  - `1aac542`, `b6a2af1`, `b8a0dc1`: `ParseError::WrongNetwork` carries
    `OtherNetwork` and compares BOLT11 `Currency` directly so simnet does not
    parse on regtest.
  - `44480de`, `5146cc5`: validates `amount=` against every method carrying an
    amount and rejects amountless methods beside it, even with no address.
  - `22b279d`, `5722580`: compares scheme against `"bitcoin"` (without colon)
    so `bitcoin:` URIs skip the LNURL override and reject LNURL in `lightning=`.
  - `d489461`, `4f183dd`: accepts `A-F`/`a-f` in percent-encoding (RFC 3986
    §2.1), normalises percent-encoded unreserved characters in keys (§2.3,
    §6.2.2.2), preserves reserved escapes (§2.2), and rejects keys outside BIP
    321's `qchar` (unlike WHATWG URL parsers such as `url` 2.5.9 that strip
    tabs/CR/LF).
  - `b4c87fb`: strips `#` fragments before query parsing (RFC 3986 §3.4).
  - `b37e389`: rejects `req-label` and `req-message` as
    `UnknownRequiredParameter` (BIP 321 forward compatibility).
  - `50562a8`: ignores a single valid optional `pop` that would not open a
    local app (BIP 321 appendix), while still rejecting duplicate or malformed
    `pop`/`req-pop`.
- **Amount consistency and async/no-std behaviour** (checked 2027-01-01,
  `50562a8`): Lightning methods must match to the msat (`src/lib.rs:1047-1055`),
  Cashu `sat`/`msat` methods must match (`:115-123, 1057-1065`), and any two
  amounts (including `amount=`) may differ by at most `MAX_AMOUNT_DIFFERENCE`
  = 100 sat (`:498, 1075-1088`); `amount=` beside an invoice with on-chain
  fallbacks must match the rounded-up satoshi amount exactly (`:595-600,
  866-871, 979-982`); amountless or other-unit methods conflict with fixed
  amounts (`:157, 1079-1087`). Parsing awaits only `resolve_hrn` and
  `resolve_lnurl` (`src/lib.rs:1287, 1336`), finishing on the first poll with a
  ready resolver. Without `std`, expiry is not checked (`:559`) and tokio is
  not pulled in; `Bolt11Invoice::expires_at` (not `std`-gated) is `None` only
  for an expiry past `Duration`'s range, which `would_expire` treats as never
  passing (`lightning-invoice/src/lib.rs:1526, 1570` at `1e8a300cc`), and the
  wallet compares it against its own clock. The crate asks crates.io for
  `lightning` 0.3.0-rc5 and `lightning-invoice` 0.35.0-rc5, so both must be
  patched to `tender-ldk-engine`'s `rust-lightning` revision to keep one
  `lightning` graph. LDK Node's `unified-payments` feature pulls a different
  fork revision (`b787f0b`) and `lightning-dns-resolver`, so Tender disables it.

### Bitcoin and Lightning protocols

- **BOLT 3** (`to_local` Output, checked 2026-11-17): the broadcaster's
  commitment output is locked for `to_self_delay`, while a revoked commitment
  is spendable immediately by the counterparty. Inference: a chain outage
  longer than `to_self_delay` prevents punishing a revoked commitment.
- **BOLT 4** (Returning Errors / Failure Messages / Requirements, checked
  2026-12-22, bkb `bolt:4`): for an already-paid payment hash, a final node MAY
  treat it as unknown or MAY succeed in accepting the HTLC.
- **BOLT 11 and BIP 173** (checked 2026-12-21 and 2026-12-22, bkb
  `bkb_lookup_bolt 11`): prefixes are `ln` + BIP 173 currency (`lnbc`, `lntb`,
  `lntbs`, `lnbcrt`); writers SHOULD use uppercase in QR codes for alphanumeric
  mode (45% more compact), and decoders MUST reject mixed-case bech32.
- **BIP 321, base58ck and rust-bitcoin** (checked 2026-12-22 and 2026-12-23):
  scheme (`bitcoin:`) and query keys are case-insensitive; `lightning=` holds a
  BOLT 11 invoice; `bitcoinaddress = *base58 / *bech32 / *bech32m`. Base58 is
  case-sensitive (`base58ck` 0.1.101 `BASE58_CHARS`, `src/lib.rs:24`);
  `rust-bitcoin` 0.32.102 `Address::to_qr_uri` (`bitcoin/src/address/mod.rs:606-633`)
  uppercases bech32 and preserves base58 case.
- **LNURL** (checked 2026-12-31, bkb `bkb_lookup_lud` 1, 6, 16 and 18): an
  LNURL is a bech32 URL, "both be uppercase or lowercase, but not mixed case",
  and its Scala and JavaScript decoding examples include one with a limit of
  2000 (LUD-01). `minSendable` "can not be less than 1 or more than
  `maxSendable`", and `metadata` "must contain one `text/plain` entry"; before
  paying, the wallet "Verifies that amount in provided invoice equals the
  amount previously specified by user", with no check of a description hash
  (LUD-06, pay flow). An address's name is "limited to `a-z0-9-_.` (and `+` if
  the `SERVICE` supports tags)", is requested at
  `https://<domain>/.well-known/lnurlp/<username>`, and `@domain` may stand for
  `_@domain` (LUD-16). A wallet must not proceed if it cannot send a
  `payerData` field marked mandatory (LUD-18, section 2).

### Unix sockets and XDG

- **unix(7)** (Linux man-pages 6.20, 2026-02-08; checked 2026-11-18 and
  2026-11-19): Linux enforces directory permissions on pathname sockets, and
  connecting requires write permission on the socket, though older BSDs ignore
  socket permissions. A newly bound socket gets permissions masked by
  `umask(2)`. `SO_PEERCRED` returns peer credentials on Linux (other systems
  have their own calls, unchecked). `sun_path` is 108 bytes on Linux (107 bytes
  plus NUL).
- **XDG Base Directory Specification 0.8** (2021-05-08; checked 2026-11-19):
  `$XDG_RUNTIME_DIR` MUST be owned by the user with mode `0700` and is removed
  on full logout.

### HTTP, JSON, SSE and web standards

- **RFC 9110 and RFC 9112** (checked 2026-11-19 and 2026-12-22): status codes
  `201` with `Location` (§15.3.2), `401` requiring `WWW-Authenticate` (§15.5.2),
  `409` (§15.5.10), `422` (§15.5.21); default port omitted in normalised `Host`
  (§4.2.3, §7.2); fragments are never sent in requests (§17.11; RFC 9112
  §3.2.1 `origin-form`).
- **RFC 9457** (checked 2026-11-19): `application/problem+json` uses `type` as
  primary identifier (relative full paths permitted where no host exists,
  §3.1.1), human-actionable `detail`, and structured extension members (§3.1.4).
- **RFC 7493 (I-JSON)** (checked 2026-11-19): exact JSON integers are bounded
  by `2^53 - 1` (`9007199254740991`, §2.2), below 21M BTC in msat
  (`2.1 × 10^18`), so exact large integers use strings; timestamps are
  recommended as RFC 3339 (§4.3).
- **RFC 6265, RFC 6749, RFC 6750 and CSP Level 3** (checked 2026-12-22):
  cookies are not isolated by port (RFC 6265 §8.5); reusing an authorisation
  code MUST deny the request and SHOULD revoke (when possible) previously issued
  tokens (RFC 6749 §4.1.2); `Bearer` challenges require at least one auth-param
  (RFC 6750 §3); `frame-ancestors` does not fall back to `default-src` (CSP
  Level 3 §6.4.2).
- **WHATWG Fetch, Fetch Metadata, Secure Contexts, WebCrypto, HTML and URL**
  (checked 2026-12-22): fetch schemes are `about`, `blob`, `data`, `file`,
  `http`, `https` (Fetch §2.1), so pages cannot dial Unix sockets; `fetch()`
  defaults to `cors` mode and sends `Origin` on non-GET/HEAD even under
  `Referrer-Policy: no-referrer` (Fetch §3.2, §5.4, §5.6). `127.0.0.0/8` and
  `::1/128` are potentially trustworthy (Secure Contexts §3.1), enabling
  `Sec-Fetch-Site` (Fetch Metadata §3; §2.3 step 4 sets `Sec-Fetch-Site: none`
  on a user-initiated navigation) and `crypto.subtle` (WebCrypto §14).
  `EventSource` takes no custom headers (HTML §9.2.2) and shares per-server
  connection limits (§9.2.7); `sessionStorage` is per-origin and copied to
  auxiliary browsing contexts (§12.2.2). Default port 80 is omitted from
  `Origin` (URL Standard; HTML §7.1.1).
- **Android and QR alphanumeric mode** (checked 2026-12-22): Android Developers
  (`<data>` manifest element, `android:scheme`) states that scheme matching in
  the Android framework is case-sensitive, unlike the RFC, so schemes must be
  lowercase. Project Nayuki `QR-Code-generator` (`qrcodegen.ts` at `9a217d4`,
  MIT): `ALPHANUMERIC_CHARSET` is
  `"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:"`, excluding lowercase letters,
  `?`, and `=`.

### Rust HTTP crates

- **`bitreq` requests** (checked 2027-01-01, fork `a3c8aa8`, spec 00, External
  evidence): a request follows up to 100 redirects by default
  (`src/request.rs`, `Request::new`), on `301`, `302`, `303` and `307` but not
  `308`, to whatever scheme `Location` names (`src/connection.rs`,
  `redirect_utils!`; `src/request.rs`, `redirect_to`). Over the limit it returns
  `TooManyRedirections` and no response, so no `Location`. `send_async` needs a
  tokio runtime, and its TLS takes rustls' process-wide provider
  (`src/connection/rustls_stream.rs`, `ClientConfig::builder`), which
  `tender-ldk-engine` installs or requires as it builds a node
  (`crates/ldk-engine/src/builder.rs:261, 1084`, `TlsCryptoProviderMissing`).
- **axum, tokio and utoipa** (checked 2026-11-19): `axum` 0.8.9 serves
  `tokio::net::UnixListener` via `Listener` (`src/serve/listener.rs:46-63`),
  allowing peer rejection at accept using `tokio` 1.54.1
  `UnixStream::peer_cred` (`src/net/unix/stream.rs:980-981`). `utoipa-axum`
  0.3.0 `OpenApiRouter::routes` registers each route and its `utoipa` 6.0.0
  OpenAPI path together (`src/router.rs:215-239`).
- **httparse, hyper and http** (checked 2026-12-22): `httparse` 1.10.1 allows
  `#` in target bytes, and `http` 1.5.0 `PathAndQuery::from_shared` truncates
  at `#`, so fragments are stripped before reaching the bridge. `hyper` 1.12.0
  `Server::on_error` answers parse errors with bare `400`, `414`, or `431` and
  closes silently on HTTP/2 prefaces (`H2_PREFACE`) or header timeouts
  (`src/proto/h1/role.rs`, `conn.rs`); timeouts require an explicit timer
  (`src/common/time.rs`, `Time::Empty`); `Client::decoder` returns `101` as a
  final empty response while skipping other `1xx` responses.

## Open questions

- **A remote client.** The design does not have one. An integrator's service on
  another machine than the daemon's (spec 00, Motivation) would be one. Settled
  by a surface that needs one, with how it authenticates; a macaroon over TCP
  is the candidate.
- **Reasons LDK Node loses.** The fork reports `Other` for a payment
  replayed after a restart, and for the later parts of a refused multi-part
  payment (spec 00, External evidence on the fork). Settled by the fork's
  upstream pull request.
- **BOLT12 and keysend sends.** Both belong in `/payments`, which they share
  with BOLT11 sends: one lifecycle, and one id type, LDK's `PaymentId`. For
  BOLT11, LDK Node makes that id the payment hash, so `/payments/{id}` keeps
  every path `/payments/{payment_hash}` has. A BOLT12 send's payment hash is
  unknown until the payee's invoice arrives, and LDK Node picks its
  `PaymentId` at random (`src/payment/bolt12/mod.rs:355, 661` at
  `ed9f725`, checked 2026-12-04). A keysend's id is the hash of a preimage
  LDK Node draws (`src/payment/spontaneous.rs:62-65`). An offer can also be
  paid many times, so a BOLT12 `POST` needs an `id` the client chooses, as a
  send on chain has, and an LDK Node patch that takes it. rust-lightning's
  `pay_for_offer` already takes the caller's `PaymentId`. Keysend has no
  caller; BOLT12 covers payments without an invoice. Settled when an offers
  path is built.
- **How long a receive may take.** One that needs inbound capacity can take
  about 70 s: 30 s for the channel to come back, 10 s for a splice-in to start,
  and 30 s for three attempts at a buy, plus 10 s if the node has just started
  and is still learning which protocols the LSP speaks. A client that gives up
  sooner does not learn anything, and once the buy has begun, the invoice is
  bought and recorded without it. The choice is a deadline for the whole
  receive, set in the library, and with it what a caller that leaves during the
  buy gets: nothing, as now, or a way to read the invoice it paid for. Settled
  by the maintainer.
- **The channel becoming usable again.** LDK Node raises no event when the
  channel with the LSP is usable after a start, so the wait before a send
  or receive polls for it. Settled by an LDK Node event for it.
