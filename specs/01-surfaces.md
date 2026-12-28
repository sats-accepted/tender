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
(Evidence). The wallet cannot do that itself: a failure's event names the
invoice and the reason but not the attempt, so one applied late can lay an
earlier attempt's reason over a later one's. An invoice is the other way round.
LDK Node's store has no record for an invoice until a payment to it is
claimable, and none for a first payment refused for its fee (Evidence). The
wallet therefore keeps an invoice's reason in its own records. A send that
older code failed has no reason in its record, and the wallet keeps the reason
its event gave.

**Rejected, until a remote client exists: TCP with a credential.** Every client
in the design runs as the user on the daemon's machine. The mobile app is not a
client: it embeds the library. A TCP port is reachable by every local user, so
it needs a credential the daemon stores and checks, a bearer token or a
macaroon. A Unix socket only the user can open needs none. A macaroon, which
can be narrowed (receive only, a spending cap), is the candidate once a remote
client is designed (Open Questions).

**Rejected: the daemon serving a browser.** A page cannot fetch any scheme that
reaches a Unix socket (Evidence), so a page needs TCP. A port on the daemon
would need a credential that the daemon stores, so the rejection of TCP above
applies. `tender web` is a client of the socket that serves the page on
loopback for the life of the command, with credentials that live and die with
that run (The web bridge). It is not the remote client of Open Questions, and
it listens on no address but `127.0.0.1`.

**Rejected: an endpoint per command (`receive`, `pay`).** An invoice and a
send each live past the request that made them and are read back later. As
resources each has a path, the request that makes one is a `POST` to its
collection, and its state is a `GET` of that path.

**Rejected: gRPC.** It needs a schema compiler and generated clients for every
surface. HTTP with JSON bodies needs neither, and Server-Sent Events carry the
event stream over plain HTTP. A client needs only an HTTP client that can dial
a Unix socket.

**Rejected: LDK Node's `UnifiedPayment` for scanned text.** It sends the
payment and does not expose a parse step, so a send through it bypasses the
wallet's own checks and records (Invoices and sends), and its feature needs a
DNS resolver and another revision of the parser below. **Rejected: a parser of
the wallet's own.** BIP 321 names bitcoin-payment-instructions as its reference
implementation (Evidence). The wallet uses it, carries fixes to it in a fork,
and offers those fixes upstream.

Spec 04 specifies storage choices and local locking. Spec 05 specifies remote
VSS single-instance leasing, and spec 06 specifies VSS freshness and rollback
detection.

## Behavior

### Processes

- One daemon runs the node for a network's directory of a data dir, from
  its start until it is stopped. No CLI command runs a node.
- On SIGINT or SIGTERM the daemon ends its event loop, stops the node and
  exits. A signal while it starts stops the node once it has started. A second
  signal while it starts or stops exits at once, which counts as a kill (spec
  04, Failure Modes).
- `Wallet::stop` reports how the event loop ended along with its own result,
  because a stop ends the only handle that could read it. It succeeds only if
  the loop stopped as told and the node stopped. If the loop ended on an error,
  either before the stop or on the event it was handling when told to stop,
  `Wallet::stop` fails with that error. A failure of the node's own stop
  carries the loop's error too, so neither error hides the other. An event of
  the node's that the loop left unhandled replays at the next start, and that
  start's repair takes up an expiry the loop left. The daemon writes the
  failure to stderr and exits 1.
- A daemon that cannot serve, as when another already answers on its
  socket, still stops the wallet it started, then exits 1. If the stop fails
  too, or a second signal quits it, stderr names both errors.
- When the node fail-stops (Failure Modes), the daemon writes the cause to
  stderr in one write and exits with code 74, sysexits' `EX_IOERR`, which
  neither an ordinary error (1) nor a panic (101) uses. It does not drain:
  every open connection drops without a response, event streams included, and a
  request admitted just before may answer `503 fail-stopped` or `500
  record-failed` first. The deployment restarts it (spec 04, Failure Modes).
- A mobile surface embeds the library and runs its node in the app's process.
  Its own spec covers when it starts and stops.

### The data dir

- The wallet runs on one network, which its configuration names: `regtest` or
  `signet` (spec 00, Boundaries). Parsing the configuration refuses any other
  name, and the error includes that name. When a surface uses a local data dir,
  the data dir holds a directory for each network a wallet has run on, named
  for it, `<data_dir>/<network>/`, holding `mnemonic` (spec 02), LDK Node's log
  (unless configured otherwise), `wallet.lock` and `store.mode` (which
  serialize daemon starts across backends), and, for local SQLite, the node's
  database (spec 04). An embedder passing a mnemonic value, a `LogSink` and a
  remote store needs no data dir or lock file (spec 04, Choosing a store). A
  wallet never opens another network's directory, so a node's state is never
  read on a network it was not made for. LDK Server lays its storage dir out
  the same way. LDK Node takes the directory it is given (Evidence).
- Spec 04 specifies where the node's state and the wallet's own records live,
  schema versioning, and the local lock file. Spec 05 specifies the remote
  store lease, and spec 06 specifies VSS freshness.

### The API

- The daemon serves HTTP with JSON bodies on a Unix socket, at the path its
  configuration names, and does not listen anywhere else.
- The socket belongs to the daemon's user alone. That user must own its
  directory, and no one else may have access to it. The daemon creates the
  directory that way when it is missing. When an existing directory does not
  meet these rules, the daemon refuses to start and names it. The socket is created
  with no permission for group or others, and the daemon refuses a connection
  whose peer, by the credentials the system reports, is another user. On Linux
  the directory alone keeps other users out. The socket's mode and the peer
  check still protect the socket on systems where the directory's mode does not
  (Evidence).
- At start the daemon tries its socket's path. If a daemon answers, it refuses
  to start, naming the path. The daemon removes a socket file that nothing
  answers on. Anything else at the path refuses the start, so a mistyped path
  never deletes a file. The daemon does this only once it holds the store's
  single-instance lock (spec 04) or remote lease (spec 05), so a second daemon
  on the same store is refused before it reaches the socket. Daemons of
  different data dirs, stores or networks given one path can both pass it when
  they start together (Failure Modes).
- On stopping, the daemon removes its socket file.
- The API is resources, each at its own path, read with `GET` and created
  with `POST` to its collection:

  | Path | Method | What |
  |---|---|---|
  | `/node` | `GET` | The node: `id`, its public key |
  | `/addresses` | `POST` | A new address of the node's on-chain wallet: `address` (spec 03) and `qr`, the text of its QR code (Invoices and sends) |
  | `/activity` | `GET` | One page of the activity feed, every change to the wallet's balance (spec 03, The activity feed; see below) |
  | `/balance` | `GET` | `spendable_msat`, `pending_msat` (spec 00, One balance), `pending`, the parts of `pending_msat`, each with `amount_msat` and `reason` plus its reason's fields (`below_dust`: `added_msat`, `limit_msat`; `below_fee`: `fee_rate_sat_per_vb`; `closing`: `channel_id` and `unlock_height`, null once the funds are released; `fee_over_limit`: `estimate_sat_per_vb`, `limit_sat_per_vb`; `fee_over_share`: `fee_msat`, `max_share_percent`; `outgoing`: `payment_hash` and `timeout_height`; `splicing`: `txid` and `confirmations`, both null until signed; `unconfirmed`: `txid`; `incoming_payment`, `no_channel` and `waiting`: none. See spec 03, The balance), `uncounted`, whether funds may be left out of both numbers (spec 03), `synced_at`, when its chain view last synced, and `lightning_synced_at` and `onchain_synced_at`, when each wallet last did |
  | `/channels` | `GET` | The node's channels, the one with the LSP among them: `channel_id`, `counterparty`, the peer's node ID, `state`, one of `opening`, `usable`, `offline` (ready but not live: its peer is not connected or the channel is not yet reestablished) or `closing` (a cooperative close has begun and is not yet signed. A channel whose close is signed or forced is not listed), `capacity_msat`, `spendable_msat` and `receivable_msat`, `funding_txid`, `funding_vout` and `confirmations`, the splice's once a splice locks and null until the funding is negotiated (`confirmations` also where LDK Node does not report it), `zero_conf`, whether its current funding locks unconfirmed, and `commitments`, one of `zero_fee`, `anchors` or `other`, these two null until the node knows them |
  | `/invoices` | `GET` | One page of invoices, newest first by creation order (`?cursor=` opaque token): `entries`, each with `path` (omitted for a key that is not a payment hash), `created_at` (RFC 3339 from the invoice, null when unreadable), and either `invoice` (as `GET /invoices/{payment_hash}` answers it) or `problem` (Problem Details for that entry); and `next`, the cursor for the next page or `null` on the last |
  | `/invoices` | `POST` | Makes an invoice from `amount_msat`, `description` and `expiry_secs`, within the daemon's liquidity-fee limit; the response also holds `lsp_fee_msat`, the most the LSP may withhold from its payment. That is the LSP's opening fee, and bLIP-52 has the LSP forward at least the payment less it. It is the opening fee of the quote bought, 0 over a channel (spec 00, Liquidity) |
  | `/invoices/{payment_hash}` | `GET` | An invoice: `payment_hash`, `bolt11`, `qr`, the text of its QR code (Invoices and sends), `amount_msat`, `description`, `expires_at` and `state`, one of `open`, `paid` or `expired`; once paid, `received_msat` and `withheld_msat`; while open, `failure`, why its latest payment was failed back, as an event gives it |
  | `/payments` | `POST` | Sends to the BOLT11 invoice in `bolt11`, bare, behind `lightning:` or in a BIP 321 `bitcoin:` URI (Invoices and sends), within the routing-fee limit, and `amount_msat` for an invoice that names no amount |
  | `/payments/estimate-fee` | `POST` | Estimates the routing fee of the send the body of `POST /payments` would make, and sends nothing: `status`, one of `estimated` (with `fee_msat`), `no_snapshot`, `no_usable_channel` or `route_not_found` (with `limit_msat`, the most one payment can carry now, null while no channel is usable), each with `max_fee_msat`, the routing-fee limit it ran under (Invoices and sends) |
  | `/payments/preflight` | `POST` | Checks the send the body of `POST /payments` would make, and sends nothing: `payment_hash`, `description` (empty where the invoice holds only its hash), `expires_at`, `attempt`, `first` or `again`, `amount_msat`, `limit_msat`, the most one payment can carry now, `fit`, `fits` or `over_with_fee`, and `max_fee_msat`, the routing-fee limit. `amount_msat`, `fit` and `max_fee_msat` are null for an invoice that names no amount when the request names none; `limit_msat` and `fit` are null while no channel is usable (Invoices and sends) |
  | `/payments/{payment_hash}` | `GET` | The send to an invoice, every attempt at it one resource: `payment_hash`, `amount_msat` and `state`, one of `pending`, `succeeded` or `failed`; once succeeded, `fee_msat`, null where LDK does not know it; once failed, `failure`, why the latest attempt did, where the wallet recorded it |
  | `/onchain-payments` | `POST` | Sends to `address` its `amount_msat`, a whole number of satoshis, or everything when `all` is true, exactly one of the two, at `fee_rate_sat_per_vb` if given and otherwise at the estimate within the on-chain fee-rate limit; `below_estimate`, true to allow a given rate under the estimate; `send_anyway`, true to send under a new `id` while another send to the same address and amount may still confirm; `id`, 32 bytes as hex, is the client's (spec 03) |
  | `/onchain-payments/{id}` | `GET` | A send on chain: `id`, `address`, `amount_msat` (what the request asked, or for `all` what the send pays once recorded or listed, null before then or if lost before signing), `fee_rate_sat_per_vb`, `estimate_sat_per_vb`, the estimate it was made against, and `state`, one of `negotiating`, `confirming`, `confirmed`, `conflicted` or `failed`; once signed, `txid`, `fee_msat` and `confirmations`; once failed, `failure` |
  | `/onchain-payments/{id}/bump` | `POST` | Replaces a `confirming` send's transaction at `fee_rate_sat_per_vb` (spec 03), returning `200 OK` with the `OnchainPayment` (for a direct send, after recording and best-effort broadcasting the replacement; for a splice-out, the pre-bump payment while the replacement negotiates) |
  | `/events` | `GET` | The event stream |
  | `/openapi.json` | `GET` | An OpenAPI document of the API, generated from the routes it serves |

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
- Each activity entry has `id`, `created_at`, when it was first recorded,
  `status`, one of `pending`, `settled` or `failed`, `delta_msat`, its signed
  change to the balance, null while that is not yet known, `finalized`,
  whether the wallet takes it as final, and `kind`, with its kind's own
  fields beside these (`state` is the finer status of a kind that has one). A
  final entry can still change: a late sweep updates its `channel_close`, and
  once 32 `unattributed` entries are unfolded, further drift is added to the
  newest (spec 03):

  | `kind` | Fields |
  |---|---|
  | `anchor_bump` | `txid`, `channel_id` and `fee_msat` (either may be null), `confirmations`, `state`: `unconfirmed`, `confirmed` or `conflicted` |
  | `channel_close` | `channel_id`, `closing_type` (`cooperative`, `local_force`, `remote_force`, `revoked` or `other`), `channel_balance_msat`, the balance before a cooperative close and null for any other, `claimed_msat`, signed, what the close's transactions brought the wallet net of what they spent of its own, `fee_msat`, `close_loss_msat`, the balance before the close less what was claimed and the fee, null until a cooperative close settles with both known, `funding_txid`, `funding_vout`, `unlock_height`, `state`: `closing` or `settled` |
  | `ln_receive` | `payment_hash`, `amount_msat`, `fee_msat` |
  | `ln_send` | `payment_hash`, `amount_msat`, `fee_msat`, null until known, and `failure`, null unless it failed; its state is `status` |
  | `onchain_deposit` | `txid`, `amount_msat`, `confirmations`, `state`: `unconfirmed`, `confirmed` or `conflicted` |
  | `onchain_send` | `onchain_payment_id`, the send at `/onchain-payments/{id}`, `address`, `amount_msat`, `fee_msat`, `returned_msat`, what of the two came back to the wallet's own addresses, `txid`, `confirmations`, `state`, as `/onchain-payments/{id}` gives it |
  | `splice_in` | `txid`, null until signed, `added_msat`, `fee_msat`, `confirmations`, `state`: `unconfirmed`, `confirmed`, `conflicted` or `failed` |
  | `unattributed` | none: a change of the balance that no other entry accounts for, all of it in `delta_msat` |

  A send the node refused as it began moved nothing and has no entry. It reads
  failed at `/payments/{payment_hash}`.
- The last page's `checkpoint` holds `opening_balance_msat`, the balance from
  before the feed's first entry, null until the wallet records it,
  `checkpoint_balance_msat` and `checkpoint_count`, the sum and number of
  entries folded out of the feed (spec 03), and `updated_at`. It is null on
  every other page, and on the last while there is neither an opening balance
  nor a folded entry.
- An activity record that is corrupt, unreadable as `InvalidData`, keyed by
  something that is not an activity id, or too large to price is that item's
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
  later `POST` tries again (Evidence). A `POST` to `/payments` for an invoice
  whose send has failed tries it again: `200 OK`, the same path, the send
  pending again. One for an invoice whose send is pending or succeeded is `409
  Conflict`, with the send's path in `Location`, even once that invoice, or
  another BOLT11 in the text, has expired: a client that retries after a lost
  response learns the send it made. The text decides which earlier sends a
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
  an amount in millisatoshis can exceed it (Evidence). An on-chain fee rate is
  a whole number of sat/vB, in a field ending `_sat_per_vb`. Times are RFC 3339
  strings in UTC (Evidence). A duration is whole seconds, in a field ending
  `_secs`.
- A send may carry its routing-fee limit (spec 00, Fee limits). When the
  request leaves it out, the daemon's configured limit applies, or the
  library's default if none is configured. An invoice request does not carry a
  liquidity-fee limit: the daemon's configured limit, or the library's default,
  applies to every receive. A send on chain may carry its own fee rate. Without
  one, the on-chain fee-rate limit applies, either the daemon's or the
  library's default. The same limit applies to a splice-in, which has no
  request to carry a rate (spec 03, Fee rate). The daemon can start without any
  fee limit configured.
- An error is a Problem Details object (RFC 9457), `application/problem+json`.
  `type` is a path under `/problems/`, one per failure mode (Evidence). `title`
  summarizes it. `detail` says what happened and what would let the request
  through. `causes` is the error with every cause it carries, outermost first.
  Further members carry its structured fields, such as the limit that refused
  it. A request the router refuses before any route runs, for a path with no
  resource, a method the resource does not take, or a body that is not JSON or
  does not fit the route, is a Problem Details object too.
- The status says who can fix it: `400` for a request that does not parse or
  whose body or query has the wrong shape (a `bolt11` that does not parse or
  whose payment methods disagree, an invalid list cursor
  `/problems/invalid-cursor`, or an unknown, duplicate, or malformed query
  parameter `/problems/malformed-query`), `413` for a body too large, `415` for
  a body that is not JSON, `404` for a resource that does not exist, `405` for
  a method its resource does not take, `409` for a request the wallet's state
  refuses (no channel with the LSP yet for a Lightning send, a send already
  pending or succeeded, to the invoice or to another the text names, a send on
  chain's `id` reused for a different request, another open send on chain to
  the same address and amount that may still confirm (unless `send_anyway` is
  true), a bump of a send on chain that is not `confirming`
  (`/problems/onchain-payment-not-confirming`), cannot be bumped
  (`/problems/onchain-payment-not-bumpable`), or already has a splice or bump
  in progress (`/problems/onchain-payment-bump-in-progress`), a send on chain
  or a receive needing inbound while a splice of the wallet's is unlocked),
  `422` for one a rule refuses (an amount of zero, an amount over the most a
  send on chain can carry, an on-chain amount that is not whole satoshis, an
  address of another network, an invoice of another network (Evidence), or an
  offer, address or Bark address of one, text to pay holding no BOLT11 invoice
  (a BOLT 12 offer, an address alone, or a method the wallet does not support)
  or a BIP 321 `req-` parameter it does not implement, a fee rate below 1
  sat/vB, too low to replace (`/problems/bump-fee-rate-too-low`, with
  `fee_rate_sat_per_vb` and `min_fee_rate_sat_per_vb`), insufficient funds for
  a bump (`/problems/bump-insufficient-funds`, with `fee_rate_sat_per_vb`), or
  under the estimate without `below_estimate`, an amount named for an invoice
  that names its own or missing for one that names none, a send to an invoice
  the wallet made, a fee over its limit, a receive needing inbound whose
  `our_to_self_delay`, amount or expiry no quote of the LSP's allows or serves
  (spec 00, Failure Modes), a Lightning send whose amount is over the most its
  next HTLC can carry, an expired invoice, the node's own refusal of a send),
  `503` while the wallet cannot answer for now (no channel with the LSP usable
  after the wait for it, or none left usable once a receive had waited for a
  splice-in to start, a splice-in still starting after a receive waited 10 s
  for it (spec 03, Receives and the splice slot), the LSP out of reach, giving
  no quote, or failing a liquidity request, the node refusing a bump
  (`/problems/bump-refused`), a direct bump while a closed channel has
  unresolved funds (`/problems/channel-unusable`), a send the node refused with
  no snapshot of the network after the RGS server failed to give one (spec 00,
  Routing), the wallet stopping, its node fail-stopped), and `500` for a
  failure of the wallet's own, such as its node's payment store failing to
  read, or failing as a send begins, before LDK has it, or its parser of text
  to pay breaking what the wallet relies on. LDK Node returns the same error
  for an LSPS2 request that timed out and for one the LSP refused, so both are
  `503` (Evidence).
- Why a payment failed, on an invoice, a send or an event, is an object
  whose `reason` names it, with its own fields. An LSP that withheld more
  than it quoted is its own `reason`, with the fee withheld and the fee
  quoted, so a client can raise it apart from the rest.
- `/events` is a stream of Server-Sent Events: every wallet event, to every
  client connected, in the order the wallet saw them. An event's type is
  its `event` field, one of `invoice_paid`, `invoice_expired`,
  `invoice_payment_failed`, `payment_succeeded`, `payment_failed`,
  `onchain_received`, `splice_in_started`, `splice_in_held`,
  `splice_in_confirmed`, `splice_in_failed`, `onchain_payment_bump_failed`,
  `onchain_payment_confirming`, `onchain_payment_confirmed`,
  `onchain_payment_conflicted`, `onchain_payment_failed` (spec 03, Events) and
  `lagged`. The data of each
  but `lagged` names the resource it is about, by path. `splice_in_held`'s
  data also carries `held`: the `pending` part it reports, tagged by its
  `reason` with that part's fields, as it was when the hold began or,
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
  `/balance` (spec 03, Events). On a clean restart LDK Node does not re-queue
  `PaymentReceived` once `claim_id` is persisted in `emitted_claim_ids` on the
  payment record (Evidence), and the wallet drains LDK Node's unacknowledged
  event queue before `Node::start()` with no client subscribed (spec 04,
  Atomicity, startup repair and crash recovery). Delivery remains
  at-least-once. A crash between persisting a claim's event and updating
  `payment_store` with `emitted_claim_ids`, or between handling an event and
  acknowledging it with `event_handled()`, replays the event on the next start.
  An event that LDK re-emits after a crash before `ChannelManager` persists can
  reach a subscribed client again. During a sustained `payment_store` write
  failure, LDK Node emits at most one copy per process, even if the host keeps
  calling `event_handled()`. Upgrading from a pre-`emitted_claim_ids` binary
  (or returning from a downgrade that dropped the odd TLV) emits one migration
  copy on first load while a monitor still holds the preimage. The wallet does
  not drop a repeat: without an acknowledgement from the client it cannot know
  which event arrived. `onchain_payment_bump_failed` is emitted only live
  (never on startup replay), only for a bump id recorded in `bump_splices`
  whose round is unsigned or dead, and only while the send still reads as
  `confirming`. A client re-reads the resource an event names, and never counts
  an event as money.
- A client too slow to keep up with the stream is told it fell behind, by
  an event of type `lagged`, and disconnected. It reconnects and reads
  again.

### Invoices and sends

- An invoice is open from when the wallet makes it until it is paid or it
  expires. Those are the only two ways it ends. It expires once LDK can no
  longer claim a payment to it, four hours past the expiry the invoice states
  (Evidence), so neither end state can later change to the other. `expires_at`
  is the invoice's own expiry, the one a payer's wallet keeps to.
- A payment to an open invoice that is failed back leaves the invoice open,
  because the payer can retry. Each such failure is an event naming why, as LDK
  Node reports it: one of its own refusals, or LDK's (spec 00, Evidence on the
  fork, which also says where it reports `Other` instead). An LSP that withheld
  more than it quoted is that event with the fee withheld and the fee quoted,
  the counterparty check of spec 00.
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
  `bolt11`, the text the API serves, in uppercase (Evidence), which a send of
  this library reads back. BOLT 11 and BIP 173 ask for uppercase in a QR code,
  because only uppercase fits its alphanumeric mode. The scheme and the key
  stay lowercase. BIP 321 has a reader accept either in any case, but Android
  matches a scheme case-sensitively (Evidence), so a wallet the system opens
  for `bitcoin` would not open on `BITCOIN:` (inference). The key sits in a
  byte segment with `bitcoin:?` and `=`, where uppercasing it saves nothing
  (inference: as a segment of its own its 9 characters cost 50 bits and a
  header against 72 bits as bytes, and splitting the bytes adds a second
  header).
- An on-chain address's QR text is the BIP 321 URI `bitcoin:` followed by the
  address, in uppercase if it is segwit (bech32 or bech32m) and unchanged if it
  is base58, whose letters mean different digits in either case (Evidence). The
  scheme stays lowercase, as in an invoice's URI.
- A send takes the text a payer scanned or pasted, and the library parses it to
  the BOLT11 invoice it pays: the invoice bare, behind `lightning:`, or as
  `lightning=` in a BIP 321 `bitcoin:` URI, with or without an on-chain address
  beside it (Evidence). Surrounding whitespace is trimmed, and case is ignored
  wherever BIP 321 and bech32 allow it, because a QR code's alphanumeric mode
  writes it all in uppercase. A `bitcoin:` URI ends at its first `#`, because
  RFC 3986 ends a query there, so nothing in its fragment is a method. A
  parameter's key is read with its percent-escaped unreserved characters
  decoded, so `%61mount` is `amount`, and a key holding a character BIP 321's
  grammar does not allow there, such as whitespace, a control character or one
  outside ASCII, refuses the whole text. Every method in the text is validated:
  one that does not parse or is of another network refuses the whole text. So
  does a `req-` parameter the wallet does not implement, including `req-label`,
  `req-message`, and `req-pop`. So do methods that disagree on the amount.
  Lightning amounts (BOLT11 and BOLT 12) must be equal to the millisatoshi, as
  must two Cashu requests' in `sat` or `msat`. Any two amounts in the text may
  differ by at most 100 sat, the parser's `MAX_AMOUNT_DIFFERENCE` (Evidence):
  this covers `amount=`, with or without an address, and each method's amount.
  An address with no `amount=` takes the invoice's amount. The exception is
  `amount=` beside an invoice with its own on-chain fallbacks, which must equal
  the invoice's amount rounded up to whole satoshis. A method with no amount
  beside one with an amount, or beside `amount=`, refuses the text too. So does
  a Cashu request with an amount in another unit, which the parser cannot
  compare, beside a method with an amount or none, or beside `amount=`. So does
  any BOLT11 in it that has expired, which the wallet checks itself. Only then
  is the first BOLT11 taken. Text with no BOLT11 is refused, naming why in this
  order: a BOLT 12 offer, then an on-chain address, then another method (Bark,
  Cashu, LNURL, or a BIP 353 or Lightning Address name). The wallet does not
  resolve names or LNURL, so parsing never reaches the network. In a `bitcoin:`
  URI an LNURL is never a method. `lightning=` holds a BOLT11 (BIP 321), so an
  LNURL there is a malformed invoice, with or without an address beside it. An
  LNURL in an optional parameter that does not hold a method, such as `label`,
  `message` or `lnurl`, is ignored. The wallet does not open proof-of-payment
  callbacks, so it also ignores a single optional `pop` with a valid value.
  Each refusal names the text it acted on, and one of another network also
  names what it found.
- A send is pending until it succeeds or fails, and pending again when a failed
  send is tried again. LDK Node records why its latest attempt failed with the
  failure, as LDK gave it. It records no reason where LDK gave none, as for an
  attempt the node released at a restart. A read takes the send's amount and
  its reason from that one record, so it never pairs one attempt's amount with
  another's reason, and an event that lands after a retry changes nothing a
  read shows. For a send older code failed, whose record has no reason, the
  wallet records the one its failure's event gives, when it handles that event.
  A read before then finds the send failed with no reason. A retry removes that
  record before it begins, and one the node refuses as it stops loses it. A
  send the wallet refuses before the node has it is the request's error and
  leaves no record. A send the node refuses as LDK takes it is the request's
  error too, and LDK Node also records it failed, with the reason LDK gives the
  same condition later (no route, an expired invoice) or none, and raises
  `payment_failed`.
- LDK Node records each attempt at a send before LDK sees it, so a send to an
  invoice whose send is pending or succeeded is refused, across restarts and
  while LDK still tracks it, and a failed send is tried again as a new attempt
  (spec 00, Evidence). If a send settles twice, the payee holds both payments,
  and only the payee can return one (Evidence). Failure Modes lists what can
  still cause this.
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
  there, naming both. CLI `bump <id> <sat/vB>` subscribes to `/events` and
  reads the send before posting `/onchain-payments/{id}/bump`. On a direct bump
  or fast splice bump, it prints the replacement and exits `0`. On an
  asynchronous splice bump, it waits on `/events` for a new `txid`, a terminal
  state, or `onchain_payment_bump_failed`. It re-reads on `lagged` or stream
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
  passed to the caller, and the invoice stays open. A send older code failed,
  first read between LDK Node marking it failed and the wallet recording why,
  ends with no reason.

### The web bridge

- `tender web` serves a web page of the wallet, and the part of the API the
  page uses, for the life of the command. Bare, it reads and receives; with
  `--allow-send` it also forwards a send, its preflight and its fee estimate,
  and says on stderr at the start that its codes open sessions that can send.
  It is a client of the daemon's socket, as every CLI command is. The daemon
  does not serve anything else and does not hold a credential (Motivation). It
  starts whether or not the daemon runs.
- It listens on `127.0.0.1` alone, at the port it is given or one the
  system picks, and speaks HTTP/1.1 only. A port that is taken refuses the
  start, naming it. Port 80 is refused: a browser leaves the default port
  out of `Origin` and `Host` (Evidence), which the bridge checks.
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
    used twice issued (Evidence). The page says a code was already used only
    when that answer verifies under the code. It shows any other answer, apart
    from a session, as a code that is not live.
  - **A session token**, kept in the page's session storage, which is per
    origin (Evidence), and sent as `Authorization: Bearer` on each request,
    until the command ends or its code is presented again. It is not a
    cookie: cookies are not isolated by port (Evidence), so a server on
    another loopback port would receive one.
  - **An event ticket**, taken with the token from
    `POST /api/events/ticket` and used once within 30 s in the query of
    `/api/events`, as `EventSource` cannot send a header (Evidence).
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
    always sends on one (Evidence; `403`);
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
  fragment, and a browser does not send one (Evidence).

  `Host`, `Origin`, `Sec-Fetch-Site`, `Authorization`, `Tender-Nonce` and
  `Content-Type` each appear at most once; a second one is refused at its
  header's check. An exchange that passes every check is answered `200`
  with a session, or `401` for a code already used or not held. Every
  `401` carries `WWW-Authenticate: Bearer realm="tender-web"` (Evidence).
  A body that ends before it is whole is a `400`, one not whole within
  30 s a `408`, and a failure of the bridge's own, such as no random bytes
  from the operating system, a `500`, each of a type of its own and signed
  when the request passed the credential and nonce checks.

  These rules hold for a request the HTTP parser reads. A request it cannot
  read gets the parser's bare `400`, `414` or `431`, without the headers below.
  An HTTP/2 preface gets no answer. In both cases the connection closes
  (Evidence).
- It forwards only these, to the daemon's routes of the same path without
  `/api`: `GET /api/activity`, `/api/node`, `/api/balance`,
  `/api/channels`, `/api/invoices/{payment_hash}`,
  `/api/payments/{payment_hash}` and `/api/events`; `POST /api/invoices`
  and `/api/addresses`; and, only with `--allow-send`, `POST /api/payments`,
  `/api/payments/preflight` and `/api/payments/estimate-fee`, each a JSON
  body under a session's token and a nonce. Without it those three paths
  are answered as unserved paths (`404`, and `OPTIONS` gets `405` with an
  empty `Allow`), never a `405` naming `POST`. It never forwards
  `/onchain-payments` or `/openapi.json`.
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
  because that directive does not fall back to `default-src` (Evidence). It
  also carries `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: no-referrer`, `Cache-Control: no-store` and same-origin
  opener and resource policies. No response lets another origin read it.
- The page is a client of the API, as the CLI is:
  - It converts every body into types that cannot hold an invalid value,
    and says when one breaks the API's contract.
  - It builds no markup from the API's text.
  - It draws an invoice's `qr` as a QR code of two segments, bytes for
    `bitcoin:?lightning=` and alphanumeric for the invoice, because the
    alphanumeric set holds the uppercase invoice but not `?` or `=` (Evidence).
  - It draws a new address's `qr` as a QR code beside the address, its
    segments chosen by bit cost.
  - It reads again what an event names, and reads everything each time
    its stream opens, its window regains focus or Refresh is pressed.
  - It lists the activity feed a page at a time, older pages on request. Any
    event, and each of those, reads the feed again from its first page, because
    an event does not name the entries it changes. Entries the user expanded
    stay expanded.
  - It holds its event stream only while it is visible, as a browser
    limits its connections to one server (Evidence).
  - It keeps `can_send` with its session, and does not offer a send where it is
    false. The bridge's refusals enforce the limit. What the page offers does
    not.

  It knows the event names of the `tender` it was built with, so another
  event of a newer daemon reaches it only through those reads.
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
    it. A browser limits its connections to one server (Evidence), so 64
    leaves room for several browsers. A page answered so has its answer
    unsigned, or gets none, and ends its session (below), so a process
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
  session (Evidence).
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
  single-session `PaginatedKVStore` and an explicit `LogSink` through
  `Wallet::start_with_store`.
- Both starts take the host's fail-stop handler, armed from the build. The node
  calls it once, in the thread whose payment-store call or write of the
  wallet's lock records (spec 03, Failure Modes) had an unknown outcome, before
  that thread logs, possibly holding a payment lock or the lock on the wallet's
  lock records, or in a `Drop`. It must return or exit the process, and must
  not call into the wallet. A handler that blocks keeps the node from stopping.
  A panic in it is caught, and the node stops itself as if it had returned,
  unless that thread is already unwinding, when the process aborts. The library
  never exits on its own. Once the node has fail-stopped, `Wallet::stop`
  answers `NotRunning` at once. The node's own stop runs on, detached, and does
  not report when it ends, so an embedder has no signal that the old node's
  work is done before it builds again on the same store.
- The library's `aws-lc-rs` feature, on by default, gives LDK Node its
  rustls provider. A host that turns it off installs a provider before
  the start, or LDK Node refuses the build (Evidence).
- When started on a local data dir, LDK Node writes its log by default to
  `ldk_node.log` in `<data_dir>/<network>/` at `Debug` level (Evidence). The
  library's settings let a host route LDK Node's logs to the `log` facade, or
  to another file path and log level, instead; `Wallet::start_with_store`
  requires an explicit `LogSink` and does not take a data dir (spec 04,
  Choosing a store).
- The daemon serves the API once its node has started. A send or receive made
  before the channel with the LSP is reestablished waits for the channel up to
  a bound, then is refused (spec 00, Failure Modes).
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
  Lightning and on-chain wallets' last successful syncs, because the balance is
  missing any close or confirmation that either wallet has not seen. It is null
  until both have synced. A failed background sync appears only in LDK Node's
  log. It does not reach a caller, an event or a status. LDK Node also keeps
  these times across restarts (Evidence), so `synced_at` is how a client learns
  the view is old. It says when the chain source last answered, not whether the
  chain source is itself behind the chain's tip. A client with an age setting
  warns when `synced_at` is null or older than the age the user sets. The CLI's
  age is 300 s unless set, which is longer than three missed on-chain syncs.
  The daemon and the CLI share a host, so its age is read on the clock that
  timed the sync. The balance also gives each wallet's own time, null until it
  has synced, so a client can say which of the two is behind. The web page (The
  web bridge) has no age setting: it shows the balance as of `synced_at`, with
  each wallet's time beside it, and a null time as not yet synced.

## Boundaries

The library owns the node, the event loop and every payment decision. The
daemon owns the process, its configuration, its signals and the API listener.
The CLI owns parsing commands, calling the API and rendering what comes back.
`tender web` owns its loopback listener, its credentials, and what it forwards
(The web bridge). Neither the bridge nor its page decides a payment.

The wallet's records of invoices, failed sends, splice-ins and sends on chain
live in the node's store under primary namespace `tender` (spec 04). A restore
does not need any of them (spec 02, Recovery from the mnemonic alone).

The daemon's configuration names the network, the store backend (SQLite or VSS,
spec 04), its data dir, and the VSS endpoint when using VSS, the chain source,
the LSP, overrides of LDK's room for a new network graph, of the on-chain
wallet's sync interval and of the defaults of the liquidity-fee, routing-fee
and on-chain fee-rate limits and of the splice-in fee share, and the API
socket's path. It comes from flags, and an environment variable can set each
one instead. The daemon does not read a configuration file. A service manager
can set flags or variables, and each value parses into the library's own type.
The network has no default: a wallet runs on the network it is told to, and
`init`, `restore` and `show-seed` take it too (spec 02). The socket's path
defaults to `tender/<network>/tenderd.sock` under `XDG_RUNTIME_DIR`, a
directory that is the user's alone, so daemons of two networks have two
sockets. If neither a path nor that variable is set, the daemon refuses to start
(Evidence). The CLI needs only the socket's path: the one it is given, or else
the network's default under `XDG_RUNTIME_DIR`. A CLI that is not given a path
therefore refuses the command unless it has both a network and that variable.
`tender web` also takes the port it listens on, by default one the system
picks, and `--allow-send` (off by default).

The API can spend the wallet's funds. A client that can open the socket is
trusted with everything the API does, as the user. The API never returns
the seed or other key material.

## Failure Modes

The table in spec 04, Failure Modes, covers store, lock and crash-recovery
failures. Spec 05, Failure Modes, covers remote VSS lease failures, and spec
06, Failure Modes, covers rollback and freshness failures.

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| The daemon is not running | The CLI refuses each command, naming the socket it tried | Unaffected; nothing moved |
| A process of another user connects to the socket | The daemon refuses the connection | Unaffected; nothing moved |
| The socket's directory is open to other users | The daemon refuses to start, naming the directory | Unaffected; nothing moved |
| The CLI stops following (Ctrl-C, a closed terminal) | Nothing in the daemon changes: the invoice stays open, the send goes on | Unaffected |
| The daemon restarts | Events in between are not replayed. A clean restart does not re-emit `invoice_paid` once `emitted_claim_ids` is persisted. An event unacknowledged or uncommitted before a crash or during a failing `payment_store` write (or a one-time upgrade/downgrade migration while a monitor still holds the preimage) can still replay on the next start. The CLI reads state again | Unaffected |
| The chain source is unreachable when the daemon starts | The daemon refuses to start, naming LDK Node's error: `Node::start` asks it for fee rates and syncs the Lightning wallet from it first (Evidence) | Unaffected; nothing moved |
| The chain source stops answering a running daemon | The balance answers from the node's last chain view, `synced_at` says when that view is from, and each wallet's own time says which sync stopped. The CLI warns once `synced_at` is older than the age the user sets. The node sees a close that the LSP tells it about over their connection. It does not see any other close, or any confirmation, until the chain source answers | The wallet's while the outage is shorter than the `to_self_delay` the wallet set the LSP. Past it, a revoked commitment the LSP broadcast can go unpunished, and what it took becomes the LSP's (Evidence) |
| A balance is read just after the daemon starts | The Lightning wallet syncs as the node starts; until the on-chain wallet's first background sync ends, the balance is the on-chain view the node last persisted, and `synced_at` and `onchain_synced_at` are from the run before, or null on a node's first start. The CLI warns if `synced_at` is older than the age the user sets, or null | Unaffected |
| Two daemons of different stores or networks, given one socket path, start together | One of them can replace the other's socket file, and the CLI reaches only the daemon that bound last. When the other stops, it removes that socket file, and neither is reachable | Unaffected; each daemon has its own store |
| A send to an invoice, offer or address of another network | Refused with `422` before the node sees it, naming what it found (an invoice's currency as BOLT 11's prefix gives it, `tbs` of `lntbs`; an offer's chains; the address; whether a Bark address is of mainnet) and the wallet's network | Unaffected; nothing moved |
| A client falls behind the event stream | It is told so and disconnected. It reconnects and reads again | Unaffected |
| A send whose record an older version lost, once LDK has pruned its payment | If it succeeded, the balance dropped and no send shows. A retry begins a new send. While LDK still tracks the payment, the retry is refused, or the send recorded succeeded if LDK lists it fulfilled. A send refused as a duplicate at its hand-off whose reservation then fails to clear can reach this case at a later start | If it succeeded, the payee's. A retry that settles pays the payee twice, and only the payee can return the second (Evidence) |
| A failed record an older version wrote over a succeeded send, once LDK has pruned its payment | A retry begins a new attempt | If it settles, the payee holds both payments (Evidence) |
| A pending record an older version left, whose success it consumed | The send shows pending forever. A retry is a `409` to it and `tender pay` following it never ends. A new invoice, with a new hash, recovers | Unaffected by the record: the payee has what settled |
| The event loop ends on an error (spec 04, Failure Modes) | `/events` answers `503` while the node runs on, and the daemon keeps serving until a signal stops it. It then names the loop's error on stderr and exits 1, even if the node stops cleanly. The next start takes up what the loop left (Processes) | Unaffected |
| The node fail-stops (a payment-store call on a send's path, or a write of the wallet's lock records, had an unknown outcome; spec 03) | Every send answers `503 fail-stopped`, then the daemon exits 74 (Processes) and every connection drops without a response. A dropped `POST` does not say whether its send reached LDK, so the client reads it after the restart, and a retry finds its record. The restart recovers. A persistent fault crash-loops until the store is fixed (spec 04, Failure Modes) | A send LDK never received: the wallet's, with nothing sent. One that settled: the payee's, even if its success failed to record. One unresolved: in its HTLC until it resolves after the restart. A refund awaiting its invoice: the wallet's, until the restarted node fails it again |
| A send's rollback write fails as LDK refuses it | The node fail-stops (row above). The restart releases the reservation, or finds the send failed, and a client reads it failed. A failed event publish after the write instead answers `500 record-failed` with the send recorded failed. After a panic in the send that the request catches instead, the node runs on, and a retry is a `409` to the stranded reservation until the next start | The wallet's; nothing was sent |
| A store that breaks spec 04's host clause loses, after the restart, a write a fail-stop left visible | A lost failure write leaves a send pending forever with nothing in LDK, as for an older version's pending record. A lost success repair returns the send to failed, so a retry once LDK has pruned it pays again. On SQLite this is an assumption, not demonstrated (spec 04, Evidence) | A lost reservation: the wallet's, nothing sent. A second payment: the payee's |
| A follower read a send pending just before its rollback's event publish failed | It misses the change until its next event or resubscription. A follower that reads after a later attempt began sees that attempt | Unaffected |
| A restart releases an attempt whose failure LDK had queued but not delivered | Its failure is applied at startup, before any client subscribes, with no reason. LDK may deliver its own failure after the start, with its reason, which a read then shows. Neither is promised | The wallet's; nothing settled |
| A page of another origin sends a request to `tender web` | Refused (`403`, `401` or `405`) before the daemon sees it | Unaffected; nothing moved |
| Another local user connects to `tender web`'s port | It is served the page's files; every API request is refused, because it holds no code | Unaffected; nothing moved |
| Another local user reads the command lines of the user's processes | They hold the page's address at most, never a code | Unaffected; nothing moved |
| Another local user reads a code from the user's terminal or a captured stdout, and uses it first | Its session reads the balance, channels and events and makes invoices and addresses, all of them the wallet's (and, with `--allow-send`, can send), until the user's page presents the code or the command ends. The terminal names the session it opened; the user's page says the code was already used, and presenting it closes that session | Unaffected without `--allow-send`; with `--allow-send`, that user can send all the wallet can send until the session closes |
| A spent code is presented again: entered in a second tab, or by anyone who read it from scrollback or a captured stdout | The session it opened is closed and its page cleared. The terminal names it, and Enter prints a new code. Whoever saw a spent code can do this for as long as the command runs | Unaffected; nothing moved |
| A code is entered 60 s or more after it was printed, unused | The page says the code is not live; Enter in `tender web` prints another | Unaffected; nothing moved |
| `tender web` stops while a page is open | The page ends its session, clears what it showed and says to run `tender web` again. The daemon goes on | Unaffected |
| A tab of a `tender web` that has stopped is reloaded, or its address opened in a new tab, while another local user's process holds its port | That process serves the page and receives any code entered there, so a live run's code gives it that run's session; any address or invoice that page, or a tab sharing its session, shows is that process's. Only the page at an address a running `tender web` printed is the wallet's | A payment to what those pages showed is that user's. Where the live run was given `--allow-send`, that user can send all the wallet can send |
| A code of a new run is entered in a tab left open from a stopped one, whose port another local user's process holds | The tab binds its id to its own origin, so the new run refuses the id that process receives and relays, and it gets no session. The page says the code is not live, or `tender web` does not answer. A page that process served itself, as in the row above, is not the wallet's and takes the code itself | Unaffected; nothing moved |
| The daemon restarts while a page is open | A read gets `502` and is retried every second, then the page reads everything again. A `POST` in flight is not retried, and the page says it may have been made. Events in between are not replayed | Unaffected |
| The daemon is not running while `tender web` is | The page shows `502` naming the socket, and retries its reads | Unaffected; nothing moved |
| A send, preflight or estimate reaches `tender web` run without `--allow-send` | `404`, and the daemon sees nothing | Unaffected; nothing moved |
| The daemon's answer to a forwarded send is lost or not whole | `502` of type `/problems/web-daemon-failed`, signed: the send may have been made. Posting the invoice again answers `409` with its path if it is pending or succeeded | With the user, or with the payee once the send succeeds |
| The port given to `tender web` is taken | `tender web` refuses to start, naming the port | Unaffected; nothing moved |

## Constraints

- Clients do not poll: a client waits on the event stream.
- Only the daemon's own user reaches the API. Through `tender web`, only a
  holder of a code it printed, used within 60 s of printing, reaches the API, and
  can send only where `tender web` was given `--allow-send`. A session that can
  send is bounded by the wallet's balance and no smaller amount.
- Amounts on the API are integer millisatoshis, never floats (AGENTS.md).

## Evidence

Read on 2026-11-17, except unix(7) on socket permissions, read on 2026-11-18,
and the entries on the XDG Base Directory Specification, unix(7) on a socket
path's size, the HTTP crates, RFCs 9110, 9457 and 7493, LDK's claim window, LDK
Node's LSPS2 errors and its BOLT11 send, read on 2026-11-19, and the lines
cited at LDK Node `5138502`, read on 2026-11-26. Evidence on LDK Node's stores,
SQLite and the lock is in spec 04, Evidence. Evidence on VSS leasing is in spec
05, Evidence, and on VSS versioning and freshness in spec 06, Evidence.

- LDK claims a payment to an invoice it made until "highest_seen_timestamp
  + invoice_expiry_delta_secs as u64 + 7200", since it adds "two hours
  here as a buffer to ensure we absolutely never fail a payment too early"
  (`calculate_absolute_expiry`, `lightning/src/ln/inbound_payment.rs:271-279`
  at `d7a9806`). `highest_seen_timestamp` is the latest block-header time
  it has seen, and Bitcoin Core accepts a block timestamped up to
  `MAX_FUTURE_BLOCK_TIME`, two hours, ahead of its clock (`2 * 60 * 60`;
  bitcoin/bitcoin `6b83576`). Inference: no payment is claimed later than
  four hours past the expiry an invoice states, on two assumptions. First,
  two errors add to at most two hours: how far the header time counted from
  ran ahead of the host's clock when the invoice was made, and how far
  `highest_seen_timestamp` trails that clock when the payment arrives. If
  chain sync lags further, LDK can still claim after the bound. Second, the
  host's clock does not jump forward past the deadline, which would end an
  invoice that LDK would still claim.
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
- LDK Node `c3eb0b6` (read 2026-12-16): `NodeEntropy` prints as
  `NODE ENTROPY` in both `Display` and `Debug` (`src/entropy.rs:115-125`).
  With no rustls `CryptoProvider` installed and its `aws-lc-rs` feature off,
  a build fails with `BuildError::TlsCryptoProviderMissing`
  (`src/builder.rs:247-251, 1615-1618`).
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
- At `c7cb3aa` (read 2026-12-23) the fork keeps the reason beside the
  record's attempt, outside `PaymentDetails`. A new attempt is written with
  none (`src/payment/store.rs:155-162`). A rollback writes its reason in the
  write that fails the attempt (`:556-576`), and so does LDK's failure when
  it binds to the attempt (`src/event.rs:2715-2732`).
  `Node::payment_record` returns the details and the failure from one read
  (`src/lib.rs:3203-3214`), and a failed outbound record with no attempt, as
  older code wrote, is `FailureProvenance::Legacy`
  (`src/payment/store.rs:343-375`).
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
- Read 2026-12-21, at LDK Node `1567da0` on rust-lightning `9eddac4ff`.
  LDK's `pay_for_bolt11_invoice` refuses an invoice that is not valid for
  the node's network, as `UnsupportedChain`, before it checks the amount or
  routes (`lightning/src/ln/outbound_payment.rs:1087-1090`), and LDK Node's
  `send_internal` maps that to `Error::InvalidNetwork`
  (`src/payment/bolt11.rs:233-238`), after it has read its store for a
  duplicate (`:168`). A simnet invoice is valid on regtest
  (`is_valid_for_network`, `lightning-invoice/src/lib.rs:1649-1655`). BOLT 11,
  "Human-Readable Part": the prefix is "`ln` + BIP-0173 currency prefix
  (e.g. `lnbc` for Bitcoin mainnet, `lntb` for Bitcoin testnet, `lntbs` for
  Bitcoin signet, and `lnbcrt` for Bitcoin regtest)", and a writer "MUST
  encode `prefix` using the currency required for successful payment". bkb
  `bkb_lookup_bolt 11`. Inference: an invoice of another network cannot be
  paid on the wallet's. LDK refuses one too, but takes a simnet invoice as
  regtest's and names no currency, so the wallet keeps its own check, which
  runs before the node sees the invoice and names the currency it found.
- Read 2026-12-21, at LDK Node `1567da0` on rust-lightning `9eddac4ff`.
  `ChannelManager::read` re-queues `Event::PaymentClaimed` while a
  `ChannelMonitor` still stores the payment preimage
  (`lightning/src/ln/channelmanager.rs:21759-21765, 21795-21799`, pruned
  by `ChannelMonitorImpl::provide_secret` at
  `lightning/src/chain/channelmonitor.rs:3558-3586` once the HTLC leaves
  current and previous holder commitments and unrevoked counterparty
  commitments). LDK Node `1567da0` wraps `PaymentDetails` in
  `StoredPaymentDetails` inside `PaymentStore` and persists
  `emitted_claim_ids: Vec<PaymentId>` at fork-private odd TLV
  `1_000_001` (`optional_vec`, omitted when empty; preserved across
  `update`, `insert_or_update`, `mutate`, and inbound `insert`,
  `src/payment/store.rs:114-396`). Under
  `inbound_payment_hash_index.lock_claim` (shared with
  `Node::remove_payment`, which no Tender surface calls; removing a
  payment while a monitor still holds its preimage would let LDK Node
  replay it on the next start), `PaymentClaimed` skips queuing only when
  the stored record is `Inbound` and `emitted_claim_ids` contains
  `claim_id` (clearing `claim_id` from `published_in_process_claims`),
  and otherwise uses `EventQueue::add_event_then` to suppress repeat
  queuing for any `claim_id` in `published_in_process_claims` (bounding
  sustained `payment_store` write failures to at most one copy per
  process even after `event_handled()`) or already unhandled in the
  queue with `claim_id == payment_id`, persist `Event::PaymentReceived`
  before updating `payment_store` with `emitted_claim_id`, and publish
  to memory and wake waiters once queue persistence succeeds even if
  `payment_store` returns an error
  (`src/event.rs:806-809, 831, 854-930, 1386-1412, 2214-2419`;
  `src/lib.rs:3182-3203`).
- Read 2026-12-20 and 2026-12-21: bitcoin-payment-instructions 0.9.0-rc1
  (crates.io, MIT OR Apache-2.0), whose `src/` equals Forgejo
  (`git.rust-bitcoin.org/rust-bitcoin/bitcoin-payment-instructions`)
  `main` at `9761188`. BIP 321, "Reference Implementation", names it. bkb
  `bkb_lookup_bip 321`. The wallet uses the fork
  `github.com/amackillop/bitcoin-payment-instructions`, branch `wallet-0.3`
  at `50562a8`, which adds thirteen commits to `9761188` (spec 00, Evidence):
  - `0913f94`: BIP 321's Appendix gives
    `bitcoin:175tWpb8K1S7NmH4Zx6rewF9WQrcZv245W?lightning=lnbc420bogusinvoice`
    as "Request funds to be paid over lightning to a BOLT 11 invoice with a
    fallback to on-chain payments". Upstream refuses it whenever the invoice
    names an amount, because only `amount=` or the invoice's own fallbacks
    give the address an amount, and the `cant_have_amt` check rejects an
    amountless method beside a fixed one (`src/lib.rs:959-963` at
    `9761188`). The fork gives the address the invoice's amount, rounded up
    to whole satoshis.
  - `1aac542`, `b6a2af1` and `b8a0dc1`: upstream's
    `ParseError::WrongNetwork` names nothing. The fork's carries
    `OtherNetwork`: the invoice's BOLT 11 currency, the offer's chains, the
    address, or whether a Bark address is of the test networks. Upstream
    refuses an invoice whose `network()` is not the one parsed for, but
    lightning-invoice's `From<Currency> for Network` maps `Simnet` to
    `Regtest` (`lightning-invoice/src/lib.rs:466-476` at rust-lightning
    `9eddac4ff`), so a simnet invoice parses on regtest. The fork compares
    the invoice's currency with `Currency::from(network)` instead, and
    names that currency.
  - `44480de` and `5146cc5`: upstream gives `amount=` only to on-chain and
    Bark methods (`src/lib.rs:881-882` at `9761188`), so a URI with neither
    checks it against nothing: `bitcoin:?amount=0.00001&lightning=<invoice
    for 2,000 sat>` parses as 2,000 sat, and beside an amountless invoice as
    configurable. BIP 321 puts the amount under "Transfer amount", which
    names no payment instruction, and allows an empty address: "The
    bitcoinaddress part of the URI MAY be left empty if there is at least
    one payment instruction provided in a query parameter". The fork
    compares `amount=` with every method that carries an amount, and refuses
    one with none beside it, with or without an address.
  - `22b279d` and `5722580`: upstream's `8460fd3` meant a `bitcoin:` URI to
    skip the LNURL override: "If we have a bitcoin: URI like
    `bitcoin:thing?lnurl=LNURL...` we really shouldn't use the LNURL
    override to only resolve the instructions as LNURL. Instead, we fall
    back to normal URI parsing." But the scheme it compares with
    `"bitcoin:"` comes from `split_once(instructions, ':')`, which drops the
    colon (`src/lib.rs:1159`, `:1193` at `9761188`), so a `bitcoin:` URI
    whose text, from its last `lnurl` to the next `&` or `#`, decodes as
    bech32, such as an LNURL in its label, takes the LNURL branch
    (`:1197-1207`). There it is resolved if it decodes to a UTF-8 URL that
    `check_lnurl_url` accepts, and refused as `InvalidLnurl` otherwise
    (`:1208-1211`), so an invoice beside it is never offered. The fork
    compares with `"bitcoin"`. BIP 321's "Query Keys" defines "lightning:
    Lightning BOLT 11 invoices", so an LNURL as `lightning=` now fails as an
    invalid BOLT 11 invoice, with or without an address, where it was
    resolved before.
  - `d489461`: upstream's `un_percent_encode` takes only `0` to `9` as hex
    digits (`src/lib.rs:667` at `9761188`), so BIP 321's own
    proof-of-payment example, `pop=initiatingapp%3a`, is refused as not
    properly %-encoded. RFC 3986 section 2.1 makes a percent-encoded octet
    `%` and two HEXDIGs and says "the uppercase hexadecimal digits 'A'
    through 'F' are equivalent to the lowercase digits 'a' through 'f'". The
    fork takes either case.
  - `4f183dd`: upstream compares each parameter's key as written, so
    `%61mount` is an unknown key, where RFC 3986 section 2.3 says URIs that
    differ by a percent-encoded unreserved character "are equivalent", and
    section 6.2.2.2 that such URIs "should be normalized by decoding any
    percent-encoded octet that corresponds to an unreserved character". The
    fork decodes those and keeps any other escape: section 2.2 says URIs
    that differ by a percent-encoded reserved character "are not
    equivalent", so `amount%3D` is another key. BIP 321's grammar gives a
    key as `qchar *qchar`, where "qchar corresponds to valid characters of
    an RFC 3986 URI query component, excluding the "=" and "&" characters".
    WHATWG URL parsers drop a tab, CR or LF anywhere in a query (`url` 2.5.9
    `src/parser.rs:75-79`, `:1548-1560`), so they read `am\nount` as
    `amount`, which upstream ignores as unknown. The fork refuses a key
    holding any character outside `qchar`, or a `%` not followed by two hex
    digits, as `InvalidInstructions`.
  - `b4c87fb`: BIP 321, "General Format": "Bitcoin URIs follow the general
    format for URIs as set forth in RFC 3986", and RFC 3986 section 3.4 ends
    the query at the first `#`. Upstream splits the whole text on `&`, so
    `bitcoin:<address>?amount=0.00002&label=shop#&lightning=<invoice for
    2,000 sat>` offers the invoice beside the address. The fork drops
    everything from the first `#` of text whose first eight characters are
    `bitcoin:` in any case, in `parse` and in `parse_resolved_instructions`,
    which a BIP 353 name's URI reaches without `parse`.
  - `b37e389`: upstream reads `label` and `message` and their `req-` forms
    into locals only to refuse a second one of each
    (`parse_resolved_instructions`, `src/lib.rs:855-901` at `9761188`), and
    the `PaymentInstructionsImpl` it builds holds neither (`:969-980`).
    BIP 321, "Forward compatibility": "If a client does not implement
    handling a query parameter which has a key prefixed with req-, it MUST
    consider the entire URI invalid." The fork refuses `req-label` and
    `req-message` as `UnknownRequiredParameter`.
  - `50562a8`: upstream refuses a URI whose `pop` or `req-pop` would not
    open a local app. BIP 321 says that only of `req-pop`, and of
    `pop=https%3aiwantyouripaddress.com` its appendix says "the wallet
    should make a payment as it normally would but MUST NOT interact with
    iwantyouripaddress.com". The fork drops such an optional `pop`, and
    still refuses a second `pop` or `req-pop`, and an optional `pop` that is
    not percent-encoded UTF-8 or has no value.

  Amounts, at `50562a8`: Lightning methods of different amounts are
  inconsistent (`src/lib.rs:1047-1055`), as are Cashu requests of different
  amounts (`:1057-1065`), where a Cashu request has an amount only in `sat`
  or `msat` (`:115-123`), and so are methods, with `amount=` counted as one
  of them (`:1075-1078`), whose amounts lie more than
  `MAX_AMOUNT_DIFFERENCE` apart (`:1088`), which is 100 sat (`:498`)
  compared in millisatoshis, so 100 sat apart is accepted and 100 sat and 1
  msat is not. An invoice with fallback addresses gives them its amount
  rounded up to whole satoshis (`:595-600`), which becomes the URI's
  on-chain amount (`:866-871`), and an `amount=` that differs from it by any
  amount is inconsistent (`:979-982`). A method with no amount beside a
  method with an amount, or beside `amount=`, is inconsistent
  (`:1083-1087`). So is one denominated in another currency, such as a Cashu
  request with an amount in another unit (`:157`), beside either of those
  or beside a method with no amount (`:1079-1087`).

  The parse is `async`. Its only awaits are the resolver's `resolve_hrn`
  and `resolve_lnurl` (`src/lib.rs:1162`, `:1211` at `9761188`), so with a
  resolver whose futures are ready it finishes on its first poll. Without
  the crate's `std` feature it checks no expiry (`check_expiry`,
  `src/lib.rs:536`) and pulls in no tokio (`std` turns on `dnssec-prover`'s
  `tokio`); lightning-invoice's `Bolt11Invoice::expires_at`, which the
  wallet compares with its own clock as `would_expire` does, is not
  `std`-gated and is `None` only for an expiry past `Duration`'s range,
  which `would_expire` treats as never passing
  (`lightning-invoice/src/lib.rs:1526`, `:1570` at rust-lightning
  `9eddac4ff`). It asks crates.io for `lightning` 0.3.0-rc5 and
  `lightning-invoice` 0.35.0-rc5, which the root's `[patch.crates-io]`
  points at rust-lightning `9eddac4ff`, LDK Node's. Measured in a scratch
  copy of the workspace (2026-12-20), and again by `just
  check-embedder-graph` for an app outside it: with both patches,
  `cargo tree -d` lists no lightning crate twice. Without the `lightning`
  patch, `lightning`, `lightning-macros` and `lightning-types` appear twice.
  Without the `lightning-invoice` patch, `lightning-invoice` and
  `lightning-types` do. A `lightning-types` patch changes nothing.
  LDK Node's `unified-payments` feature takes another revision
  (`b787f0b` of a fork) with `lightning-dns-resolver`; the wallet builds
  LDK Node without it.
- **Who holds a second payment** (read 2026-12-22, BOLT 4 in bkb `bolt:4`,
  updated 2026-12-22; LDK Node `c7cb3aa` on rust-lightning `9eddac4ff`).
  The payer cannot take back an HTLC the payee settled, so a send that
  settles twice is the payee's to return. BOLT 4 lets a payee keep it: "A
  _forwarding node_ MUST NOT, but a _final node_ MUST: if the payment hash
  has already been paid: MAY treat the payment hash as unknown. MAY succeed
  in accepting the HTLC." (*Returning Errors*, *Failure Messages*,
  *Requirements*). An LDK Node payee keeps it: its `PaymentClaimable`
  handler claims again with the stored preimage, rather than failing back,
  a payment to a Succeeded record or to a Spontaneous record of any status
  (`src/event.rs:1919-1941`); only a match with no stored preimage is
  refused as a duplicate. Expiry rarely helps: LDK fails an HTLC for an
  invoice whose payment secret it issued only once its expiry is before
  the latest block's timestamp
  (`lightning/src/ln/inbound_payment.rs:497-500`), which lags wall time
  (`channelmanager.rs:3037-3040`), while the payer's LDK refuses to start a
  send past the invoice's wall-clock expiry
  (`outbound_payment.rs:1706-1712`). So only an in-flight retry arriving
  after the payee's block time passed the expiry comes back.
- **A pruned payment** (read 2026-12-22, rust-lightning `9eddac4ff`). LDK
  keeps a succeeded payment with no HTLC left for seven timer ticks and
  prunes it at the eighth (`lightning/src/ln/outbound_payment.rs:59`,
  `:2549-2551`), and drops an abandoned one once no parts remain
  (`:2695-2706`). Until then a send to
  its ID is refused as a duplicate, which is what refuses a retry whose
  record an older version lost.
- Read 2026-12-22, the live documents. Fetch (WHATWG), §2.1: "A fetch
  scheme is "about", "blob", "data", "file", or an HTTP(S) scheme." "An
  HTTP(S) scheme is "http" or "https"." Inference: no scheme a page can
  fetch reaches a Unix socket. §3.2, "append a request `Origin` header",
  step 4: "Otherwise, if request's method is neither GET nor HEAD, then:";
  4.1 "If request's mode is not "cors", then switch on request's referrer
  policy:", under which "no-referrer" is "Set serializedOrigin to `null`.";
  4.2 "Append (Origin, serializedOrigin) to request's header list." The
  `Request` constructor (§5.4), for a string input, has step 5.5 "Set
  fallbackMode to "cors"" and step 16 "Let mode be init["mode"] if it
  exists, and fallbackMode otherwise", and `fetch()` builds its request
  with it (§5.6, step 2). Inference: the page's `fetch` of a path is in
  `cors` mode, so its `POST` carries its own `Origin` under
  `Referrer-Policy: no-referrer` too.
- Read 2026-12-22. Fetch Metadata, §3,
  "append the Fetch metadata headers for a request", step 1: "If r's
  current URL is not an potentially trustworthy URL, return." (sic); §2.3,
  step 4: `Sec-Fetch-Site` is `none` for "a navigation request that was
  explicitly caused by a user's interaction with the user agent". Secure
  Contexts, §3.1, step 4: "If origin's host matches one of the CIDR
  notations 127.0.0.0/8 or ::1/128, return "Potentially Trustworthy"."
  Web Cryptography API, §14: `[SecureContext, Exposed=(Window,Worker)]
  interface SubtleCrypto`. Inference: a page at `http://127.0.0.1` gets
  the Fetch Metadata headers and `crypto.subtle`, which signing needs.
- Read 2026-12-22. HTML (WHATWG), §9.2.2: `EventSource`'s constructor is
  `constructor(USVString url, optional EventSourceInit eventSourceInitDict
  = {});`, with `dictionary EventSourceInit { boolean withCredentials =
  false; };`, so a page cannot give it a header. §9.2.7: "Clients that
  support HTTP's per-server connection limitation might run into trouble
  when opening multiple pages from a site" that each hold an
  `EventSource`. §12.2.2, the `sessionStorage` getter: it "Returns the
  `Storage` object associated with that window's origin's session storage
  area", and "After creating a new auxiliary browsing context and
  document, the session storage is copied over." Inference: a context
  opened from the page shares its session; a browser's own duplicating of
  a tab is outside the standard and may copy it too. The URL Standard,
  port state: "Set url's port to null, if port is url's scheme's default
  port; otherwise to port." HTML §7.1.1, the ASCII serialization of an
  origin: "If origin's port is non-null, append a U+003A COLON character
  (:), and origin's port, serialized, to result." RFC 9110 §7.2: "The
  "Host" header field in a request provides the host and port information
  from the target URI"; §4.2.3: "If the port is equal to the default port
  for a scheme, the normal form is to omit the port subcomponent."
  Inference: a page at `http://127.0.0.1:80` sends
  `Origin: http://127.0.0.1` and `Host: 127.0.0.1`.
- Read 2026-12-22. RFC 9110 §17.11: "fragment identifiers used within
  URI references are not sent in requests". RFC 9112 §3.2.1:
  `origin-form = absolute-path [ "?" query ]`. httparse 1.10.1,
  `src/lib.rs`: a target byte may be any of `URI_MAP`,
  `b'!'..=0x7e | 0x80..=0xFF`, which holds `#`. hyper 1.12.0,
  `src/proto/h1/role.rs`, builds the target with
  `http::Uri::from_maybe_shared(uri_bytes)?`, and http 1.5.0,
  `src/uri/path.rs`, `PathAndQuery::from_shared`, cuts it there:
  `if let Some(i) = fragment { src.truncate(i as usize); }`. Inference: a
  target with a fragment reaches the bridge without it, and the bridge
  cannot tell it had one.
- Read 2026-12-22. hyper 1.12.0, `src/proto/h1/role.rs`,
  `Server::on_error`: a parse error of the method, a header, the URI or
  the version is answered `StatusCode::BAD_REQUEST`, `Parse::TooLarge`
  `REQUEST_HEADER_FIELDS_TOO_LARGE` and `Parse::UriTooLong`
  `URI_TOO_LONG`, a bare head; `_ => return None` for any other error.
  `src/proto/h1/conn.rs` matches `H2_PREFACE`,
  `b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"`, and a head not read in time
  is `crate::Error::new_header_timeout()`, neither of which `on_error`
  answers. `src/common/time.rs`, `Time::check`: a timeout left at its
  default with no timer set is dropped (`Time::Empty => { warn!(..);
  None }`). `Client::decoder`, `101 => return Ok(Some((DecodedLength::ZERO,
  true)))`, while `100 | 102..=199` are skipped. Inference: the bridge's
  checks and headers reach only requests the parser read; the server needs
  a timer for its head timeout; and a daemon's `101` reaches the bridge as
  a final answer with no body.
- Read 2026-12-22. BOLT 11, "Encoding Overview", "Requirements", a writer:
  "SHOULD use upper case for QR codes (see BIP-0173)". BIP 173, "Bech32",
  under "Uppercase/lowercase": "inside QR codes uppercase SHOULD be used, as
  those permit the use of alphanumeric mode, which is 45% more compact than
  the normal byte mode", and "Decoders MUST NOT accept strings where some
  characters are uppercase and some are lowercase". Inference: that rule
  holds of the bech32 string, so of the invoice alone, not the URI around
  it. BIP 321, "ABNF grammar": "The scheme component ("bitcoin:") is
  case-insensitive, and implementations must accept any combination of
  uppercase and lowercase letters. The query parameter keys are also
  case-insensitive."; "Query Keys": "lightning: Lightning BOLT 11 invoices";
  "Appendix", "Examples", a BOLT 11 invoice with no fallback:
  `bitcoin:?lightning=lnbc420bogusinvoice`. Android Developers, the
  manifest's `<data>` element, `android:scheme`: "Scheme matching in the
  Android framework is case-sensitive, unlike the RFC. As a result, always
  specify schemes using lowercase letters." Inference: the scheme's case
  matters only where the system dispatches the URI, not in a wallet's own
  scanner. QR Code generator (Project Nayuki, MIT),
  github.com/nayuki/QR-Code-generator, `typescript-javascript/qrcodegen.ts`
  at `9a217d4`, `QrSegment`'s `ALPHANUMERIC_CHARSET`: "The set of all legal
  characters in alphanumeric mode",
  `"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:"`, which holds no
  lowercase letter, `?` or `=`.
- Read 2026-12-22. RFC 6265, §8.5: "Cookies do not provide isolation by
  port. If a cookie is readable by a service running on one port, the
  cookie is also readable by a service running on another port of the
  same server." RFC 6749, §4.1.2: "If an authorization code is used more
  than once, the authorization server MUST deny the request and SHOULD
  revoke (when possible) all tokens previously issued based on that
  authorization code." RFC 9110, §15.5.2: "The server generating a 401
  response MUST send a WWW-Authenticate header field (Section 11.6.1)
  containing at least one challenge applicable to the target resource."
  RFC 6750, §3: "All challenges defined by this specification MUST use the
  auth-scheme value "Bearer". This scheme MUST be followed by one or more
  auth-param values." CSP Level 3, §6.4.2: "frame-ancestors will
  not fall back to the default-src directive's value if one is
  specified."
- Read 2026-12-23. BIP 321, "ABNF grammar": `bitcoinaddress = *base58 /
  *bech32 / *bech32m`. base58ck 0.1.101, `BASE58_CHARS` (`src/lib.rs:24`),
  holds both cases of most letters as separate digits, so uppercasing a
  base58 address changes its value. rust-bitcoin 0.32.102,
  `Address::to_qr_uri` (`bitcoin/src/address/mod.rs:606-633`): "If the
  address is bech32, the address becomes uppercase. If the address is
  base58, the address is left mixed case", as `format!("bitcoin:{:#}",
  self)`.

## Open Questions

- **A remote client.** The design does not have one. An integrator's service on
  another machine than the daemon's (spec 00, Motivation) would be one. Settled
  by a surface that needs one, with how it authenticates; a macaroon over TCP
  is the candidate.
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
