# Spec 00: Overview

## Motivation

Self-custodial Lightning for merchants, in the tools they already use: a point
of sale, a shop, a platform's plugin, each built by an integrator on the
wallet's library. It is as easy to use as Phoenix. It is built on LDK and
works against an LSP that its maintainer runs on LDK Server. The keys, the
channel state and every payment decision stay with the user. The LSP only
sells inbound liquidity and relays payments. Being paid is what a merchant
needs first, so a receive that just works comes before a send that does. A
consumer wallet on the same library is where the stack is tested in daily use.
Where its needs and a merchant's conflict, the merchant's win.

Phoenix, with a merchant as its user, sets the bar: one channel to the LSP, a
single balance covering on-chain and Lightning funds, and a receive that works
on first launch without the user knowing what a channel is. Every mechanism
below exists to match that on LDK. It uses LDK's released protocols where they
are enough and the smallest extension where they are not.

The wallet has six parts, each specified in its own spec as it is built:

- **Liquidity**: how the wallet gets inbound capacity from the LSP and what it
  pays for it.
- **Balance**: splicing on-chain funds in and on-chain sends out, so the user
  sees one number (spec 03).
- **Payments**: sending and receiving over the one channel, with routes from
  Rapid Gossip Sync.
- **Keys**: the BIP39 mnemonic, key derivation and what a restore recovers
  from the seed alone (spec 02).
- **Storage**: where the node's state and the wallet's records live. It covers
  local stores (spec 04), one running instance on a remote store (spec 05),
  and freshness against remote rollback (spec 06).
- **Surfaces**: a daemon serving an HTTP API, with a CLI as its client (spec
  01), for an integrator's service or a desktop. The other surface is the
  library embedded in an app: a mobile wallet or an integrator's own.

**Rejected: orange-sdk.** It keeps balances below a threshold in a trusted
backend, Spark operators or a Cashu mint, and only larger ones in a
self-custodial LDK Node channel. This wallet's only counterparty is the LSP
its maintainer runs, and the LSP is trusted only until a splice confirms.
orange-sdk's Spark backend is wired to hosted operators on every network,
regtest included, and the SDK is pre-release and not on crates.io (External
evidence).

**Rejected: bLIP-36 on-the-fly funding, Phoenix's own mechanism.** It splices
liquidity into the one channel when a payment arrives, priced by liquidity
ads. LDK does not implement liquidity ads, and keeps dual funding behind a
build flag (External evidence). Building both into LDK's channel state
machine, for a bLIP and a BOLT change that are still open pull requests, is
out of proportion to what the wallet needs.

**Rejected: a protocol of our own.** New liquidity messages that only this
wallet and this LSP speak would have no other implementation to test against
and no spec to hold the LSP to, and it would be tempting to drop the fee quote
along the way. The splice branch below adds no message: it is the splice
option proposed for bLIP-52 (External evidence).

**Rejected: channels whose commitment pays a fee.** On non-anchor and anchor
channels the LSP proposes a commitment feerate and the wallet closes the
channel when it judges that feerate too low. A wallet and an LSP reading
different fee sources can disagree in a fee spike, and the user loses the
channel for it (External evidence). Non-anchor channels would let the wallet
close alone without coins of its own, but only at the feerate last agreed, and
LDK does not support the legacy anchors Phoenix started on. Zero-fee
commitments remove the feerate from the channel. LDK documents them as needing
an on-chain reserve, and the wallet relies on the LSP instead.

**Rejected: LSPS2 exactly as written, a new channel for each shortfall.**
Every new channel splits the balance, costs an on-chain open, and leaves
payments larger than any one channel to multi-part routing. The user would
see channels.

**Rejected, for now: rbitcoin as the chain source.** rbitcoin is a full node
that serves Electrum. If LDK Node still synced over Electrum, rbitcoin would
replace both Bitcoin Core and the server in front of it (External evidence).
Its release refuses a zero-fee commitment on every path. Its fixes are
unreleased, and the LSP's node gets past LDK Node's version check only by
rbitcoin reporting itself as a Core version it is not. It has its own
consensus code, which is pre-1.0. Serving only the wallets through it would
add a second full node beside the LSP's Core (External evidence). Inference: a
wallet syncing through the release would not see the LSP's force-close until
it confirmed, and a second consensus implementation would sit between the
wallets and the LSP. For the wallets, this is reopened once LDK Node syncs
from something rbitcoin serves (Electrum again, or the rbitcoin chain source
tnull has started) and a release carries its #1407, #1160 and #1159. For the
LSP's node, it is reopened by rbitcoin 1.0.

## Behaviour

### One channel

- The wallet has at most one usable channel, and it is with the LSP. The
  wallet never opens a channel to anyone else, and only accepts channels from
  the LSP.
- An open from any other peer, or one that does not use zero-fee commitments,
  the LSP's included, is refused before it is accepted: the opener gets an
  error naming the reason, the wallet logs a warning, and nothing reaches the
  chain.
- The LSP adds capacity to that channel by splicing. It opens a new channel
  only when the wallet has none.

### Liquidity: LSPS2 on the wire, a splice when a channel exists

- When a receive needs more inbound capacity than the channel has, the wallet
  buys it through LSPS2 (bLIP-52): it fetches the LSP's
  `opening_fee_params`, refuses any that exceed the wallet's limits, and buys
  with the one it accepts. The invoice routes through the
  `jit_channel_scid` the LSP returns.
- When the payment arrives at the LSP:
  - If the wallet has no channel, the LSP opens one at zero confirmations, as
    bLIP-52 specifies.
  - If the wallet has a channel, the LSP splices its own funds into it, the
    same amount it would open a channel with, and both ends send
    `splice_locked` as soon as `tx_signatures` are exchanged. The LSP forwards
    the payment once it has sent and received `splice_locked`. This is the
    splice option of the bLIP-52 revision in lightning/blips#65. That revision
    forwards after `tx_signatures` alone. In LDK, a payment larger than the
    channel's old room cannot be forwarded that early (External evidence).

  The wallet cannot tell the two apart on the wire until the channel or the
  splice arrives, and it checks both the same way. If the wallet disconnects
  or the splice fails before `tx_signatures` are exchanged, the LSP fails the
  payment back at once (Failure modes).
- A receive larger than the channel is bought like any other, whatever the
  channel opened with. Each end's in-flight cap is the value of each funding,
  so the splice raises it with the channel (Boundaries & constraints, External
  evidence). The LSP splices only if the wallet's advertised cap carries the
  payment, which it always does for a wallet whose cap follows splices.
- Either way the LSP forwards at least the payment less the quoted fee. The
  wallet claims it only if the fee withheld is at most the `opening_fee` it
  bought (bLIP-52 §5). Otherwise it fails the payment back to the payer. The
  receive returns that fee with the invoice, so the user sees it before any
  payer pays. Over a channel with room, the fee is zero (External evidence).
- When the channel already has enough inbound capacity, the invoice routes
  over the channel itself and the LSP takes only its routing fee.
- The LSP adds more inbound capacity than the payment needs, by its own
  policy, so that most receives find the channel already large enough and need
  no splice. Every splice costs an on-chain transaction. Without the margin,
  each receive that outgrows the channel would pay for one.
- The wallet asks the LSP for a `to_self_delay` of 1,440 blocks (~10 days) by
  default, against LDK's 144 (~1 day), configurable in the library's settings
  down to LDK's 144-block minimum (`BREAKDOWN_TIMEOUT`). 1,440 equals the
  LSP's `max_client_to_self_delay`, so if the LSP lowers its maximum, the
  wallet refuses the receive before any invoice exists, naming both our delay
  and the highest the LSP allows (Failure modes, External evidence).

### Zero confirmations, and whose trust it is

- The wallet accepts the LSP's channel at zero confirmations and locks every
  splice on it at zero confirmations. It extends this trust only to the LSP.
  On a splice the trust covers the whole channel balance, not only the amount
  the splice adds (Failure modes).
- The LSP locks a splice at zero confirmations only when the wallet
  contributed no inputs or outputs to it. A splice the wallet contributes to
  waits for the LSP's configured depth, at least one block, because the wallet
  could still double-spend coins it spent. In LDK 0.3 this is configuration.
  The LSP's LDK Server locks a splice it alone contributes to on an LSPS2
  client channel at 0, and sets `inbound_splice_min_depth` to its depth. The
  wallet sets inbound to 0 and outbound to 1, so that a splice of its own
  locks after a confirmation and can be fee-bumped until then (spec 03).
- Whoever funds a splice reserves the coins it selected from the moment it
  selects them until the splice confirms or is abandoned. No other open,
  splice or on-chain send may spend a reserved coin, and the reservation
  survives a restart. A coin spent twice by accident does the same damage as
  one spent twice on purpose (Failure modes). The exception is the wallet's
  own force-close. To pay its fee, it may spend a coin reserved for a splice
  that is not yet signed. It may also spend a coin of a signed splice round
  that has not locked and that spends the closing channel's funding output,
  because the close's commitment already conflicts with that round. It may not
  spend a coin of an open, of a locked round, of a round on another channel,
  or a coin held for a reason unknown (External evidence).

### What the defaults trust

The LSP never holds the user's keys, and is trusted for liveness and
liquidity. The defaults also trust it, and others, in the ways below, and
seven of them put funds at stake (Failure modes). Until the LSP's open or
splice confirms, the LSP could double-spend the funding and take what the
channel holds. With no fee reserve, a received payment the LSP does not settle
can expire into its hands. The same can happen when the LSP operator's chain
source does not relay the wallet's close. If the wallet stays offline past
`our_to_self_delay`, the LSP could broadcast a revoked state and claim the
channel before the wallet penalises it. On VSS under default
`TakeoverOnStart`, a second concurrent or thawed instance can broadcast a
revoked commitment before hitting a refused write or renewal. On stateless VSS
without a local freshness cell, a rolled-back store can broadcast a revoked
commitment before reconnecting, on reconnecting after the LSP has closed the
channel, or against a colluding LSP, and lose the channel balance under BOLT
5. Each trust buys something the user would otherwise wait for, hold or run.
These are a receive that does not wait for a block, a single balance, a fast
cold start, a stateless or serverless host, or not needing a node of the
user's own. Each row names what the default trusts and the section that owns
it. What the snapshot server is trusted with, and the cost of trusting less,
are inferred from that section, not specified:

| Trust | Default | Trusting less would cost | Owner |
| --- | --- | --- | --- |
| The LSP does not double-spend its open before it confirms, with the amount received at stake | Accepted at zero confirmations | The first receive waits for the open to confirm | Zero confirmations |
| The LSP does not double-spend its splice before it confirms, with the whole channel balance at stake | Locked at zero confirmations | A receive that needs a splice waits for it to confirm | Zero confirmations |
| The LSP confirms a force-close when the wallet has no coins to, with a received payment the LSP does not settle at stake | The wallet keeps no fee reserve | Coins held on chain, outside the balance | Channel type |
| The LSP does not broadcast a revoked state while the wallet is offline longer than ~10 days, with the channel balance at stake | `our_to_self_delay` of 1,440 blocks (equal to the LSP's `max_client_to_self_delay`) | Longer lockup for the LSP on a force-close. Raising `our_to_self_delay` past the LSP's `max_client_to_self_delay` makes the wallet refuse receives needing inbound liquidity | Liquidity |
| No second active or thawed instance broadcasts a revoked commitment before hitting a refused VSS write or renewal, with the channel balance at stake | `TakeoverOnStart` on VSS (serverless-safe, and enforces one valid writer, not one running process) | Every device sharing the store configured with a persistent local `device_id` (`DeviceId` policy) or `Strict` policy (requiring explicit `--force-takeover <epoch>` after every unclean stop) | spec 05, Acquisition, lease policy and handoff |
| The VSS server does not roll back channel state, with the channel balance at stake (when an offline HTLC timeout broadcasts before reconnecting, when the wallet reconnects after the LSP closed the channel and before that close confirms, or when the LSP colludes with the VSS operator) | Stateless VSS with no local freshness cell | A local durable `FreshnessCell` (non-volatile storage, app storage, or a file on disk), or a local SQLite store | spec 06, Default stateless mode and its hard limit |
| The snapshot server's view of the network | Routes from a Rapid Gossip Sync snapshot | A cold start waits for gossip from peers | Routing |
| The chain source relays the wallet's force-close and reports blocks and fees truthfully, with a received payment the LSP does not settle, the channel balance if the LSP publishes a revoked state, and the wallet's coins on chain at stake | The LSP operator's Esplora server | A Bitcoin Core and an Esplora server of the user's own | Boundaries & constraints |
| The chain source keeps the scripts, transactions and outputs the wallet watches private | The LSP operator's Esplora server | A Bitcoin Core and an Esplora server of the user's own | Boundaries & constraints |

Which of these become settings, and on which surfaces, is open (Open
questions).

### Channel type: zero-fee commitments

- The channel uses zero-fee commitments: the commitment transaction pays no
  fee and carries a keyless pay-to-anchor output. Whoever holds the commitment
  and has coins can get it confirmed by spending that output in a child
  transaction. Neither side ever proposes a commitment feerate, so the two
  cannot disagree on one.
- The wallet does not offer keyed anchors and accepts no inbound channel
  without zero-fee commitments (One channel).
- The wallet holds on-chain coins only until they splice into the channel
  (spec 03), and does not keep any as a fee reserve. Without them, it relies
  on the LSP to get a force-close confirmed, the same trust Phoenix users
  place in their LSP.
- When the wallet closes the channel itself, its confirmed coins pay for the
  child, and it broadcasts the commitment and the child together. With too few
  coins for the target rate, it pays the highest rate they allow, down to 253
  sat/kWu (Fee limits). With too few for that rate, it broadcasts neither
  (unless the commitment's actual fee already meets the relay and replacement
  floors), so nobody else can see the commitment and pay for it. It keeps trying
  while it runs, across restarts too, so a deposit made later gets the close
  out once it has confirmed, meets the replacement floor under the fee ceiling,
  and the wallet has synced it (External evidence). While it waits, the balance
  estimates the deposit it needs (spec 03, Closing the channel).
- The user can close the channel, to leave the LSP or when the LSP does not
  answer: cooperatively, or by force-close, which is refused on a store whose
  freshness is not proven (spec 06, Closes the user asks for).

### One balance

- The balance the user sees is what the wallet can spend: its side of the
  channel, less any payment on its way out. The LSP does not hold a channel
  reserve against the wallet, so the user can send the whole balance. A
  reserve would show only as funds the user owns but cannot spend, for a
  reason no user needs to know. On-chain funds the wallet receives are spliced
  into the channel, and on-chain sends are spliced out of it (spec 03). The
  wallet does not show the user a separate on-chain balance.
- An amount that is neither spendable nor resolved (a deposit not yet
  spliced in, a splice-in waiting for the LSP's depth, an incoming payment not
  yet claimed, a closed channel's funds not yet swept) is shown as pending
  beside the balance, never added to it, each part with why it waits. So is a
  payment on its way out for longer than one should take, which may still
  arrive or come back (spec 03, The balance).

### Fee limits

- Every fee the wallet can be charged has a limit: the LSP's liquidity fee on
  a receive, the routing fee on a send, and the on-chain fee rate of a splice,
  an on-chain send, or a closed channel's sweep. A fee over its limit is
  refused or held, never paid silently. The refusal or hold names the limit,
  and also the quote or estimate if there is one. An on-chain send may name its
  own fee rate instead (spec 03, Fee rate).
- The wallet's own force-close and its claims on that close's payments have a
  limit of their own, 25 sat/vB by default
  (`--max-close-fee-rate-sat-per-vb`). Nobody can refuse these fees and try
  later, so a fee over the limit is not refused. The wallet pays the limit
  instead. These fees are bounded as follows (External evidence):
  - The target is LDK Node's 6-block estimate for a close with pending HTLCs
    and for a claim that uses a preimage, and its 12-block estimate otherwise.
    The wallet never pays over 4 times that estimate.
  - A claim never pays more than the value of the payments it claims allows.
  - With `allow_close_fee_above_limit` on, which is the default, claimed
    inbound payments can raise the limit. Both the close and a claim that uses
    a preimage may then pay up to their share, by weight, of the claimed value,
    within 4 times the estimate (a preimage claim is still bounded by its
    weight share even below the limit). `--no-close-fee-above-limit` turns this
    off.
  - A claim that only reclaims a timed-out payment always stays within the
    limit.
  - While a transaction is unconfirmed, each new block raises its rate by a
    quarter, and by 1 sat/vB at least, within the bounds above. A replacement
    also pays what BIP 125 requires over the transaction it replaces. When it
    cannot, the wallet broadcasts the earlier transaction again, unchanged.
  - A replacement may spend the coin that the pending transaction spends, so
    a wallet with one coin can still raise the fee.
  - With too few coins for the target, the close pays the highest rate the
    coins allow. It first tries to keep change for the claims on payments to the
    wallet, if the rate left is still at least the 144-block estimate.
- Each limit has a default in the library, and the user can override it. No
  limit has to be set. A default lets ordinary payments through and refuses a
  quote far above what the market charges. Each value below names its source,
  and a limit that another spec owns gives its default there. The defaults for
  the splice-in and send fee rates and the splice-in fee share are in spec 03.
- A splice, a send and a closed channel's sweep have separate on-chain fee
  limits, because only a send has a user waiting. An automatic splice-in is
  bounded at 25 sat/vB (`--max-splice-in-fee-rate-sat-per-vb`) and 30% of its
  value (`--max-splice-in-fee-percent`), so that deposits are not held up by
  ordinary rises in fees. A closed channel's sweep shares the same 25 sat/vB
  (`--max-sweep-fee-rate-sat-per-vb`) and 30% (`--max-sweep-fee-percent`)
  defaults as static startup configuration. A send that names no rate is
  bounded at 15 sat/vB (`--max-onchain-send-fee-rate-sat-per-vb`), since its
  user can name a higher one (spec 03, Fee rate).
- The routing-fee limit defaults to 1% of the amount plus 50 sat, the limit
  LDK applies to a send that names none (External evidence).
- The wallet chooses among the LSP's quotes itself: the cheapest
  `opening_fee` for the amount (bLIP-52, "Computing The `opening_fee`")
  among the quotes that allow the wallet's `our_to_self_delay`, serve the
  amount and outlast the invoice. It buys that quote only if the fee is within
  the liquidity-fee limit and less than the amount, which bLIP-52 has the LSP
  require (External evidence). While the LSP does not answer, or refuses the
  buy, the wallet starts over with fresh quotes, three times in all, and
  checks each choice again.
- The liquidity-fee limit is a share of the amount, 2% by default, and an
  optional maximum total, unset by default. Both hold when both are set, so
  a total only tightens the share. They are set in the wallet's
  configuration rather than with each receive.
- The 2% is the maintainer's choice of a general bound, not any LSP's price. A
  share fits a tip and a large receive at once, which a total cannot. It has
  no absolute ceiling, so a 10,000,000 sat receive may pay 200,000 sat. It
  suits an LSP that charges a rate, and refuses small receives from one with a
  minimum fee: the 10,000 sat minimum in LDK Server's sample config (External
  evidence) is over 2% of any receive below 500,000 sat. A user of such an
  LSP raises the share.
- A receive that may need inbound capacity has an amount. The wallet does not
  issue an amountless LSPS2 invoice, since without an amount a quote has no
  fee to check before the invoice exists.

### Routing

- The wallet takes its view of the network from a Rapid Gossip Sync snapshot
  and computes routes itself, so a cold start can pay once the snapshot is
  applied.
- Each snapshot download has LDK Node's 5 s unless the library's settings
  give it longer: a full snapshot over a slow link takes longer than that
  (External evidence).
- A new network graph reserves LDK's default room unless the library's
  settings name the nodes and channels to reserve: on mainnet the default is
  room for the whole public network, which a device with little memory cannot
  spare. On other networks the default reserves no room (External evidence). A
  graph read back from the node's store is sized from its contents and ignores
  `network_graph_capacity`.
- Network graph persistence (`persist_network_graph`) defaults to `true` so
  desktop and SQLite nodes warm-start routing without re-downloading a
  snapshot. Setting `persist_network_graph` to `false` keeps the graph in
  memory only: startup skips reading the persisted `network_graph` key (so an
  oversized or corrupt legacy key cannot fail boot) and constructs a fresh
  graph using any configured `network_graph_capacity`, while background
  processing skips serialising and writing the graph during hourly pruning and
  on shutdown without disabling stale-channel pruning or failed-payment graph
  updates. Pre-reserved tombstone-proof sizing via `network_graph_capacity`
  holds only when `persist_network_graph` is `false`.
- Runtime RGS limits (`RgsLimits`) default to `None` on every field, leaving
  graph and entry counts uncapped while keeping the engine's built-in 15 MiB
  (`RGS_SNAPSHOT_MAX_SIZE`) download cap for `max_snapshot_bytes`. Untrusted
  public-gossip per-entry fields (per-node socket addresses above
  `max_node_addresses`, per-node custom `NodeFeatures` above
  `max_feature_bytes`, and per-channel `ChannelFeatures` above
  `max_feature_bytes`) use per-entry containment: the oversized entry is
  skipped without allocating its bytes while keeping `node_ids` slots and SCID
  delta decoding intact, and skipped counts are logged at `warn`.
  Server-controlled limits (`max_snapshot_bytes` — including the built-in
  15 MiB default — `max_channels`, `max_nodes`, and v2 `default_node_features`
  above `max_feature_bytes`) reject the snapshot atomically before mutating
  the graph, returning
  `NodeError::GossipUpdateBoundExceeded(GraphSyncBoundError)`, except where
  the in-place replacement below applies.
- `max_channels` and `max_nodes` bound the resulting graph, not just the
  incoming snapshot. When an incremental RGS delta (timestamp above `0`)
  exceeds `max_channels` or `max_nodes`, the engine drops the delta HTTP body
  first so two snapshot bodies are never live in memory together, fetches the
  full snapshot at timestamp `0`, pre-validates it, clears the graph in place
  to reuse its allocated tables, and applies the full snapshot. Likewise, when
  a cold sync at timestamp `0` exceeds `max_channels` or `max_nodes` against a
  non-empty persisted graph (such as one saved mid-replace), the engine
  replaces the graph in place from the body already downloaded. If either
  replacement fails or exceeds bounds, the previous graph and sync timestamp
  stay untouched.
- `WalletStatus::rgs_sync` reports the outcome of the most recent RGS attempt
  (`RgsSyncStatus::NotSynced`, `Synced { timestamp }`,
  `Rejected(GraphSyncBoundError)`, or `Failed`) without blocking on an
  in-flight download.
- A send made before any snapshot is applied, by a wallet with a channel,
  first syncs one, or takes the outcome of a sync already in flight, while it
  waits for the channel with the LSP. So it waits up to the download timeout
  while the server cannot be reached: without a snapshot the send has no graph
  to route on. A snapshot without an update does not count as applied
  (External evidence), so on such a network every send syncs first.
- If the sync fails and leaves no snapshot, the send still goes ahead on what
  the invoice's route hints reach, since a payee one hop past the LSP needs no
  graph. The wallet refuses up front only what cannot succeed, as spec 03 does
  for a send within the in-flight cap. If the node then finds no route, the
  refusal names the RGS server, with the sync's failure as its cause.

### Waking a mobile surface

A mobile OS suspends a backgrounded app and drops its connections, and every
receive in this spec needs the wallet connected to the LSP while the channel
or splice is made. On a mobile surface the wallet registers a webhook with
the LSP through LSPS5 (bLIP-55), and the LSP calls it whenever it needs the
wallet and the wallet is offline:

- `lsps5.payment_incoming`: a payment is waiting. The LSP holds it briefly,
  the wallet wakes, connects, and the receive proceeds as above.
- `lsps5.expiry_soon`: an HTLC on the channel is within 24 blocks of a
  timeout that would close the channel. The wallet wakes and settles it,
  since a force-close is the costliest thing that can happen to a wallet
  with no coins of its own.
- `lsps5.liquidity_management_request`: the LSP wants liquidity back. The
  wallet wakes so the LSP can splice out of the one channel instead of
  closing it.
- `lsps5.onion_message_incoming`: onion messages are waiting, such as a
  request for an invoice against one of the wallet's offers.

A notification only wakes the wallet. It does not carry an amount, and the
wallet acts only on what it then learns over its connection to the LSP. The
daemon does not register a webhook.

## Failure modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| LSP offline, no payments pending | Cannot send or receive. The balance is still shown | The wallet's. Nothing is at risk while it waits, and nothing closes the channel |
| LSP goes silent after the wallet revealed the preimage of a payment it received | The payment shows as received but the channel stops updating | At risk: the LSP can wait for the payment's expiry and claim it on chain. To claim it first the wallet has to be running, with confirmed coins it has synced that cover both its commitment and its claim (Open questions) |
| The wallet closes the channel with too few confirmed coins for the target rate | The close goes out at the highest rate the coins allow, lowering the rate to return change or waiting when a no-change burn would exceed the fee ceiling. With too few for 253 sat/kWu it waits unless the commitment's actual fee already meets the relay and replacement floors, and a deposit gets it out once it confirms and meets the replacement floor under the fee ceiling | The wallet's, but for a payment it has claimed that expires first, as in the row above |
| The wallet closes the channel while fees are high, or its close stays unconfirmed for many blocks | The close and its claims raise their rate up to the limits of Fee limits, then wait | The wallet's, less the fees. The channel's balance does not pay the close's fee |
| The mempool minimum is above what Fee limits allows for the close | The chain source refuses the close (inference), which the wallet broadcasts again until the minimum falls or the user raises the limit and restarts | The wallet's, but for a payment it has claimed that expires first |
| Another transaction that spends the same output pays a higher total fee, such as the LSP's commitment with a child of its own | The chain source refuses the wallet's package (inference from BIP 125 rules 3 and 4). The other transaction confirms, or the wallet's does once the other leaves the mempool | The wallet's. It claims its payments from whichever commitment confirms |
| A force-close holds claimed payments to the wallet, fees are above the limit, and `allow_close_fee_above_limit` is on | The close and the claims pay above the limit, within the bounds of Fee limits | The wallet's, less the fees |
| As above, with `allow_close_fee_above_limit` off | The close and the claims stay at the limit and may not confirm before the payments expire | The wallet's, but for the payments that expire first, which the LSP can then claim |
| The LSP goes silent and so does the chain source its operator runs: it drops the wallet's close, hides new blocks or inflates the fee estimates | The close stays unconfirmed however many coins the wallet has, or pays far more than it needs to | The wallet's, but for a payment it has claimed that expires first, which the LSP can then claim. A chain source of the user's own avoids it (What the defaults trust) |
| The wallet starts on a stale store (a rolled-back server or a restored backup, spec 06) that holds a sent payment at least 3 blocks past its expiry, or a received one it has claimed that expires within 36 blocks or has expired | The wallet closes the channel on a revoked commitment, and broadcasts it at once if it has confirmed coins that meet the replacement floor under the fee ceiling (or if the commitment's actual fee already meets the relay and replacement floors). Otherwise the close is saved, across restarts, and goes out if a deposit confirms, meets the replacement floor under the fee ceiling, and arrives while the channel's funding is still unspent. An honest LSP the wallet reaches closes on its latest state, and once that confirms a deposit sends nothing, so for a queued close with no coins at the start the loss takes an LSP that is unreachable, holds its close back or cannot get it confirmed (External evidence) | The LSP can claim the whole channel balance once the revoked commitment confirms. If the LSP's close confirms instead, the wallet is paid its balance |
| The wallet starts on a stale store, such as when it restarts after halting on the LSP's proof that it is stale (spec 06), after the LSP has closed the channel and before the wallet has seen that close confirm | The LSP no longer knows the channel and answers the wallet's `channel_reestablish` with an invalid one, on which the wallet closes on its own revoked commitment, sent or saved as in the row above. No payment need be near its expiry. A host never starts from an old copy, and after such a halt does not start a wallet with coins on chain until the LSP's close has confirmed (spec 06, External evidence) | The LSP can claim the whole channel balance once the revoked commitment confirms. If the LSP's close confirms instead, the wallet is paid its balance |
| LSP quotes over the liquidity-fee limit | The receive is refused before an invoice exists, with the cheapest quote's fee for the amount, the limit, and the payment sizes the LSP serves | Nothing moved |
| The amount is outside every quote's payment-size range | The receive is refused before an invoice exists, with the payment sizes the LSP serves. No quote has a fee for the amount | Nothing moved |
| The invoice would outlast every quote that serves the amount | The receive is refused before an invoice exists, with the longest expiry those quotes allow | Nothing moved |
| The LSP answers with no quote, which bLIP-52 allows it, or only ones that expire too soon to back an invoice | The receive is refused before an invoice exists, as one to ask again later | Nothing moved |
| Every quote's `max_client_to_self_delay` is below the wallet's `our_to_self_delay` | The receive is refused before an invoice exists, naming the wallet's delay and the highest `max_client_to_self_delay` the LSP allows | Nothing moved |
| The LSP lacks the coins for a buy its quote allowed | The invoice exists, and the LSP fails the payment back when it arrives, before forwarding anything. The wallet sees only an invoice that stays unpaid. The LSP quotes a fixed payment-size range and checks its coins only then. The fork at `8902f23` fails the payment back with `temporary_channel_failure` so the payer can retry (`unknown_next_peer` once `valid_until` passes, or on upstream LDK without the fork patch; External evidence, Open questions) | The payer keeps it |
| No route to the payee within the routing-fee limit | The send is refused with the limit and the node's "no route". LDK does not say which limit stopped the route (External evidence). On a cold start with no snapshot, see RGS snapshot unavailable | Nothing moved |
| The channel to the LSP is not reestablished after the node starts (a daemon start, a mobile wake) | A send or receive waits briefly for it, then is refused. A receive never buys a second channel for it | Nothing moved |
| LSP withholds more than it quoted | The payment is failed back, and the wallet raises an event naming the fee withheld and the fee quoted. The invoice stays open for a retry (spec 01) | The payer keeps it. The LSP's splice or channel, if made, holds only the LSP's funds |
| The wallet disconnects or rejects an open before it is signed, or a splice fails before `tx_signatures` are exchanged (including client disconnect during negotiation) | For a splice, the LSP cancels the unnegotiated splice; in either case it fails the incoming payment back at once with `temporary_channel_failure` so the payer can retry (`unknown_next_peer` once `valid_until` passes; upstream LDK without the fork patch always fails intercepted payments with `unknown_next_peer`, a permanent failure, contrary to bLIP-52 §5 and lightning/blips#65; External evidence) | The payer keeps it and can retry |
| A receive larger than the wallet's in-flight cap, on a channel opened before both ends ran the patch that lets the cap follow splices, whose cap stays at the opening value (Boundaries & constraints) | The invoice is made and stays unpaid until it expires: the LSP fails the payment back before it splices, as `existing_client_buys = "splice_or_fail"` says, so nothing reaches the wallet. The LSP never buys a second channel for it, nor a splice that could not carry it | The payer keeps it |
| A force-close while the channel's open or latest splice is unconfirmed | No commitment confirms until that transaction does: the commitment is a TRUC (v3) transaction, the open or splice is not, and BIP 431 does not allow relaying a TRUC transaction with an unconfirmed non-TRUC ancestor (inference from BIP 431 rule 2 and the v2 open and splice, not tried on the harness) | Unchanged, but locked in the channel until the open or splice confirms. If it never does, see the double-spend rows |
| Client disconnects after `tx_signatures` are signed, before `splice_locked` completes (1-RTT hold) | The splice is already signed and broadcast. On reconnect the splice locks. The LSP holds the intercepted forward in persisted `pending_reestablish_forwards` until `channel_reestablish` and forwards it once `ChannelReady` (`splice_locked`) fires | Unchanged. If the client stays offline past the HTLC's CLTV expiry, LDK sweeps and fails the payment back to the payer |
| Client stays offline while an unconfirmed splice or pending reestablish holds an intercepted payment | LDK's CLTV expiry sweep fails the held HTLC back to the payer once its expiry is reached. The broadcast splice remains on-chain | The payer keeps the payment. The LSP retains its spliced capacity on the channel |
| The wallet and the LSP start a splice at once (quiescence tie) | BOLT 2 makes the funder, the LSP, the quiescence initiator, so the LSP's splice goes first. Neither side's queued contribution joins the other's splice or aborts it. The wallet initiates its own once the LSP's ends. A buy that arrives while the wallet's splice is unlocked is held by the LSP until that splice locks. The HTLC's own expiry ends that wait long before `valid_until` does: the wallet refuses the payment one block after it was sent, plus a block for each block of expiry the payer added (spec 03, External evidence). That is why the wallet refuses such receives first (spec 03) | Unaffected |
| Third party spams dust to one of the wallet's on-chain addresses | The on-chain wallet's sync asks by script and pages through that address's whole history, 25 transactions a request, from the first page on every sync. Once that takes longer than LDK Node's 60 s on-chain sync timeout, every on-chain sync fails (inference). The Lightning sync asks by transaction and outpoint and is unaffected (External evidence) | Unaffected. The on-chain view and `synced_at` stop advancing while on-chain syncs fail |
| LSP double-spends a zero-confirmation open | The new channel and the payment received through it disappear | The LSP. This is the trust the wallet places in it, and the reason it is placed in the LSP only |
| LSP double-spends its input to a zero-confirmation splice, on purpose or because it reused a coin it had not reserved | The splice never confirms. The old funding output is still unspent, but the wallet's commitments on it were revoked by the updates made after the splice locked, so the channel can only be closed by the LSP or on a revoked state | The LSP can take the whole channel balance, not only what the splice added (inference from how splicing reuses commitment numbers, not traced in LDK's code) |
| The wallet broadcasts a revoked state | Nothing. Only a buggy or malicious wallet does this, or one on a stale store (above) | The LSP claims the state's outputs with the revocation key. With no reserve the wallet's side of that state may be empty, so the wallet risks nothing by trying. This is the risk the LSP accepts for its clients. On a stale store that side can be the whole channel balance (above) |
| The LSP and the VSS operator collude to stall a cooperative close on a rolled-back store | After two one-minute timer ticks the wallet force-closes on its own commitment, which is revoked (spec 06, Closes the user asks for) | The LSP can claim the whole channel balance |
| RGS snapshot unavailable | Sends route on the last snapshot applied. On a cold start a send routes on the invoice's route hints alone, and one they do not reach is refused, naming the RGS server and why the sync failed (Routing) | Unaffected |
| RGS snapshot exceeds bounds (built-in 15 MiB download cap or configured `RgsLimits`) | The previous valid graph and sync timestamp stay unchanged. Receives are unaffected. `WalletStatus::rgs_sync` reports `RgsSyncStatus::Rejected` with the exceeded bound; sends route on the prior graph if one exists, or on route hints alone on a cold start, refusing with `PayError::NoSnapshot` carrying `NodeError::GossipUpdateBoundExceeded` if no route is found | Unaffected |
| A store write stalls while the wallet stops | The stop waits. The event loop awaits an event's acknowledgement without blocking a thread, but ends only between events. `Wallet::stop` awaits `Node::stop_async` on the runtime without blocking a thread, up to each phase's stop timeout | Unaffected |
| Wallet state lost, seed kept | See Open questions | See Open questions |

## Boundaries & constraints

The wallet owns its keys, its channel state, its payment decisions and the
user's fee limits.

The LSP owns its liquidity and how it prices it. The wallet relies on the LSP
to:

- be a public node of its own, with announced channels, so that payers can
  route to the wallet through it;
- open zero-fee commitment channels, any other type being refused;
- serve LSPS0 and LSPS2, and LSPS5 to a wallet that registers a webhook;
- open its channel to the wallet at zero confirmations, and accept splices on
  it;
- splice into the wallet's existing channel when one exists, instead of
  opening a second (the splice option of lightning/blips#65, an open
  revision of bLIP-52);
- lock its own splices at zero confirmations when the wallet contributed no
  inputs or outputs, and those the wallet contributes to at a depth of at
  least one, accepting their RBF until then (spec 03);
- initiate its buys only in splices of its own, never joining the wallet's
  (spec 03);
- reserve the coins behind every open and splice it funds until that
  transaction confirms, across all its clients;
- negotiate zero-fee commitments, and get a force-close of the wallet's
  channel confirmed when asked;
- open its channel without holding a reserve against the wallet, carrying the
  risk that a client broadcasts an old state while having nothing of its own
  to lose;
- be reachable whenever the wallet sends or receives, since every payment
  crosses its channel.

The LSP runs LDK Server on a patched LDK stack where upstream lacks what this
spec needs: LDK Node's LSPS2 service, which LDK Server runs, has no splice
branch (External evidence). The splice branch is tracked upstream. Until it
lands, the LSP carries the patch, and the patch is offered upstream. Both ends
pin LDK Node main past ldk-node#1037 (`a99d50c`), which reserves the coins
behind an open or a splice, and the LSP's LDK Server carries a commit that
builds it against that revision until upstream LDK Server moves to it
(External evidence). Until those patches are upstream, only an LSP on the
forks' revisions does all of the above. The splice option is an open bLIP-52
revision, and several of the behaviours rely on patches the forks carry (Open
questions, Leaving the forks). An LSP on another implementation needs the same
behaviours, and those on the wire need a BOLT or bLIP rule before it can be
relied on for them (Beyond the BOLTs and bLIPs, below).

The LSP's operator runs the chain source: Bitcoin Core v29 or later, unpruned,
which the LSP's node uses over RPC, with Blockstream's electrs in front of it
serving the wallets Esplora's REST API (External evidence). The wallets do not
sync from that Bitcoin Core. LDK Node's bitcoind chain source takes RPC
credentials, which Bitcoin Core treats as significant control over the node
and the files it can reach. Bitcoin Core also says that its command whitelists
are not a robust boundary between users. And its RPC is not built for the
public Internet (External evidence). The wallets use Esplora because LDK Node
dropped Electrum, and over Esplora LDK's Lightning sync asks by transaction
and outpoint, so no third party can grow what that sync downloads. The risk is
that LDK drops this REST API too (External evidence). The wallet broadcasts a
zero-fee commitment and its child as a package, which the server passes to the
node's `submitpackage`. LDK Node refuses to start with zero-fee commitments
against a server that does not take a package. The chain source sees every
script, transaction and output the wallets watch. It is trusted for privacy as
the LSP is for liquidity. The wallet also depends on an RGS server, which its
configuration names as it names the Esplora server. The library has no default
for either, although LDK Node would sync, if no server were named, from
`https://blockstream.info/api` (External evidence). A mobile surface adds a
notification delivery service. This is the server its webhook points at, which
checks the LSP's signature on each notification and passes it to the mobile
OS's push service.

What the wallet reads from the Esplora server is bounded wherever the bound
gives a payer no way to stop the sync. BDK's on-chain sync asks by script, so
whoever pays one of the wallet's scripts adds to what it downloads, and a
history page holds each transaction as JSON, which has no consensus bound: one
standard transaction can take about 6.9 MB of it. BDK fails the whole sync
when one script's history fails, so a cap on JSON would let any payer stop the
on-chain wallet from syncing if history pages were read under it. The wallet
leaves LDK Node's `EsploraResponseLimits::max_response_size` unset by default
(External evidence). It takes each transaction raw instead, at most 4,000,000
bytes by consensus, and reads the history pages and single-transaction
summaries only for txids, status and prevouts, streamed. Because those
payer-inflatable bodies bypass `max_response_size` under
`EsploraTxSource::Raw` and are bounded by the history budgets instead,
`EsploraLimits::with_max_response_bytes` (unset by default, mapping to
`EsploraResponseLimits::max_response_size`) lets a host with limited memory
bound the remaining fixed-shape GET JSON, text and hex responses in both
Esplora clients (External evidence). The wallet caps a raw body at 4 MiB. It
does not follow redirects, which could lead to another host. It keeps 512
bytes of an error body, which reaches its logs. It keeps at most 4 MiB of one
transaction's prevouts and 16 MiB of a page's. No standard transaction's
prevouts take more than about 0.55 MB, so only a miner can trip the first,
which fails the sync. Past the second, a transaction keeps its txid and status
but not its prevouts, so its fee is unknown, and the sync goes on: 16 MiB
keeps the prevouts of about 40 of the largest standard transactions, of the up
to 75 a page lists, and the four pages read at once hold at most 64 MiB
(External evidence). Those three limits (the parallel request count and the
per-transaction and per-page prevout budgets) are the library's defaults. Its
settings let an embedder with less memory tighten them within safety floors.
These are 1 to 64 parallel requests (LDK Node's clamp bounds), at least 640
KiB (655,360 B) per transaction so no standard transaction can trip the sync
failure, and a page budget at least as large as the per-transaction one, plus
an optional `EsploraLimits::with_max_response_bytes` cap of at least 64 KiB
(65,536 B), well above `GET /blocks`' 4-6 KiB summary page so a misconfigured
cap cannot pass start and fail every on-chain sync (External evidence).

The wallet runs on the network its configuration names, regtest or a signet
(spec 01, The data dir). Any signet works. Every signet has one genesis block
(BIP 325), so LDK's chain hash, which is the genesis block's, is the same on
all of them, and LDK's checks of a peer's `init` and of an RGS snapshot cannot
tell one signet's from another's (External evidence). Every signet's invoices
share one BOLT11 prefix too. Which signet the wallet is on, Mutinynet among
them, is the one its chain source, RGS server and LSP serve. Nothing in the
wallet or LDK tells one signet from another, so keeping the three on one
signet is left to whoever configures them (inference from the checks above).

### Hard constraints

- Lightning from LDK Node, pinned to a revision of its main branch on both the
  wallet and the LSP, on LDK 0.3-rc5: zero-fee commitments, splice records and
  per-contribution splice depths are in no release of LDK Node. Both run the
  same revision, apart from wallet-only patches that change nothing said to a
  peer, and LDK Server is built against it: splicing moved feature bits
  between LDK 0.2 and 0.3 (Optech Newsletter #392), and two ends on different
  revisions can fail to splice. While one end has moved and the other has not,
  both must still resolve the same LDK revision (apart from wallet-only
  patches that change no feature bits, wire messages or persisted formats),
  and LDK Node must set the feature bits the same way (External evidence).
  Where the wallet needs LDK Node to do more, it pins that revision plus its
  own patches, carried in a fork and offered upstream, which change what LDK
  Node tells the wallet and do not change anything it says to a peer. The
  exceptions are the rust-lightning patches that change what each end says to
  the other, and both ends run them: the two spec 03 names, RBF eligibility
  decided per splice and contributions only in splices their owner initiates,
  and the in-flight cap that follows splices. In that one, an end whose cap is
  100% of the channel, LDK's default for an unannounced channel, which LDK
  Node keeps, advertises `u64::MAX` and enforces each funding's value instead,
  and each end caps its peer's advertised value at each funding's value where
  it uses it (External evidence). Every pre-release dependency is pinned to
  the commit its External evidence was read at.
- Each fee limit has one default, defined in the library, and every surface
  lets the user override it.
- Zero-confirmation trust is per peer and granted to the LSP alone.
- Amounts are integers: millisatoshis or satoshis, the unit in the type.

### Beyond the BOLTs and bLIPs

What the wallet and the LSP do on the wire that no merged BOLT or bLIP
specifies, or that one forbids. Merged bLIP-52 has no splice, so the splice
rows are measured against lightning/blips#65, the open revision that adds it.
Each row needs a BOLT or bLIP rule before an LSP on another implementation can
be relied on to do the same. Behaviour that stays inside one end (coin
reservation, the depth each end waits for) needs none. Where each rule belongs
is inferred from the standard's text, not proposed by it. The last column was
checked on the date in External evidence.

| What the ends do | What the standard says | Where it belongs | Proposal |
|---|---|---|---|
| The LSP splices a buy into the client's existing channel (Liquidity) | bLIP-52 opens a new channel for every buy | bLIP-52 | lightning/blips#65, open |
| The LSP forwards a splice buy only after `splice_locked` both ways (Liquidity) | blips#65: the LSP "MUST NOT require the `splice_locked` message before forwarding". BOLT 2 bounds an HTLC by every pending funding | blips#65 | None found |
| Each end's in-flight cap follows each funding: at 100% an end advertises `u64::MAX` and enforces each funding's value, and the LSP splices only if the client's cap carries the payment (Liquidity, Hard constraints) | BOLT 2 sets `max_htlc_value_in_flight_msat` only when the channel opens, and sets no upper bound on it | blips#65, for the LSP's check and for the LSP advertising a cap that does not limit the client below each funding (`u64::MAX` at 100%). Also a BOLT 2 TLV on `splice_init` and `splice_ack` only for a cap below 100% (Open questions) | None found |
| A buy the LSP cannot splice is failed back, never opened as a second channel (Failure modes) | blips#65 lets the LSP fall back to an open | blips#65 | None found |
| The LSP initiates the buy splice and the client adds nothing to it. A buy arriving while a splice of the client's own is unlocked is held until that splice locks, and failed back once its HTLC is too close to expiry, or `valid_until` passes (Failure modes) | BOLT 2 lets the acceptor contribute in `splice_ack`, and forbids `splice_init` while another splice is unlocked. blips#65 says what the LSP does in neither case | blips#65 | None found |
| The LSP holds a buy's payment across a disconnect after `tx_signatures`, and across its own restart, until the splice locks (Failure modes) | blips#65 covers a disconnect only before `tx_signatures` | blips#65 | None found |
| A buy splice locks at zero confirmations, which the client trusts the LSP for (What the defaults trust) | blips#65 leaves bLIP-52's Trust Models, written for a funding transaction, unchanged | blips#65 | None found |
| A channel opened at zero confirmations without the `option_zeroconf` channel type, whose splices lock at a depth chosen per splice and can be fee-bumped until they lock (spec 03) | BOLT 2 ties both `tx_init_rbf` and sending `splice_locked` at once to "`option_zeroconf` has been negotiated", and does not say whether the init bit or the channel type counts | BOLT 2: what "negotiated" means, or a per-splice rule for `tx_init_rbf` and `splice_locked` | None found |
| The LSP holds no reserve against the client (One balance) | BOLT 2: the receiver of `open_channel` "MUST fail the channel" if `dust_limit_satoshis` is greater than `channel_reserve_satoshis` | BOLT 2 and BOLT 9, `option_zero_reserve` | lightning/bolts#1140, open |

## External evidence

### Protocol specs (BOLTs, bLIPs and BIPs)

- **bLIP-52 (LSPS2)** (checked 2026-11-15, 2026-12-08, 2026-12-18, 2026-12-21;
  bkb `bkb_lookup_blip 52`):
  - "Flow (LSP Trusts Client Model)": "The LSP recognizes the next hop SCID as
    being a JIT channel request, and opens a 0-confirmation channel to the
    client".
  - "1. API Information": `lsps2.get_info` takes only a `token`, so a menu is
    not for an amount, and "The LSP MAY return an empty array".
    "`max_client_to_self_delay` is a maximum number of blocks that the client
    is allowed to set its `to_self_delay` parameter."
  - "2. Request JIT Channel": on a buy that names `payment_size_msat`, the LSP
    "MUST check that the resulting `opening_fee` is strictly less than the
    `payment_size_msat`".
  - "Computing The `opening_fee`": prints the division as `/ 10000000` (ten
    million) and the rounding constant as `999999` in the formula and
    `9999999` in the bullet after it, but its two reference routines use
    `+ 999999` and `/ 1000000`, and §1 defines `proportional` per 1,000,000
    msat. The wallet follows the routines.
  - §5 "Channel Opening And Forwarding": "The client MUST check that the sum
    of all `extra_fee`s in a single multipart payment ... is less than or
    equal to the `opening_fee`", "The LSP MUST ensure that all parts forwarded
    sum up to at least `payment_size_msat - opening_fee`", and "The
    client-provided `to_self_delay` is less than or equal to the agreed-upon
    `max_client_to_self_delay`." §5 describes a channel open only; splicing is
    not in merged bLIP-52.
  - §6 "Post-opening Normal Operation": "the client MUST use the `alias` for
    future invoices on the channel".
- **lightning/blips#65** ("LSPS2: Support splice-in for JIT provisioning",
  open, head `d96ea05`, last updated 2026-07-20; checked 2026-11-22 and
  2026-12-07 on GitHub): "the LSP MAY satisfy an LSPS2 buy by performing a
  splice-in instead of opening a new channel. This choice does not change any
  LSPS2 messages or parameters and is transparent to the client." Says the LSP
  "SHOULD splice-in the full amount of the incoming payment", "MUST forward
  only after ... both peers have exchanged the `tx_signatures` message", "MUST
  NOT require the `splice_locked` message before forwarding", and on client
  disconnect or splice failure before `tx_signatures` "MUST fail the incoming
  payment parts with `temporary_channel_failure`". tnull's review (2025-09-08)
  asks for a MUST equal to channel-open liquidity, questions the MUST NOT on
  `splice_locked`, and flags `min_lifetime` across a splice as unanswered.
- **bLIP-55 (LSPS5, Active)** (checked 2026-11-16; bkb `bkb_lookup_blip 55`):
  "If the LSP needs some action from the client, but the client is not
  currently connected to the LSP, the LSP contacts all registered webhooks."
  Notification methods: `webhook_registered`, `payment_incoming`,
  `expiry_soon` ("within 24 blocks of being timed out, and the timeout would
  cause a channel closure"), `liquidity_management_request` (closing or
  splicing out), and `onion_message_incoming`. Each notification is signed
  with the LSP's node key and the delivery service "MUST validate the
  signature". "Client: Webhook URL Schema" warns that an open-source client
  reveals its URL scheme and recommends a client signature or 256-bit token.
- **bLIP-36 and liquidity ads** (checked 2026-11-15): bLIP-36 (on-the-fly
  funding, `lightning/blips#36`, open) uses dual-funding, splicing and
  liquidity ads (`lightning/bolts#1153`, open) and recommends 0-conf.
- **BOLT 2 status and quotes** (checked 2026-12-07 on GitHub, BOLT 2 at
  `1914628`): Channel Splicing (`lightning/bolts#1160`, merged 2026-03-23) and
  zero-fee commitments (`lightning/bolts#1228`, merged 2026-05-04) are merged;
  `option_zero_reserve` (`lightning/bolts#1140`) is open. On `open_channel`,
  the receiver "MUST fail the channel if: ... `dust_limit_satoshis` is greater
  than `channel_reserve_satoshis`", and for `max_htlc_value_in_flight_msat`
  "MAY fail the channel if ... it considers `max_htlc_value_in_flight_msat`
  too small" with no upper bound (`splice_init` and `splice_ack` carry no
  field to change it). On RBF, a peer "MUST NOT send `tx_init_rbf` if
  `option_zeroconf` has been negotiated". Under "Splice Completion",
  `splice_locked` requirements state: "If `option_zeroconf` has been
  negotiated: SHOULD send `splice_locked` immediately after exchanging
  `tx_signatures`", and HTLCs are bounded so "payments must be valid for all
  splice transactions". No open BOLT/bLIP proposals were found for rows marked
  "None found" in Beyond the BOLTs and bLIPs.
- **BIP 431 (TRUC)** (checked 2026-11-22): rule 2 states "Any TRUC
  transaction's unconfirmed ancestors must all be TRUC".
- **BIP 54 (sigops limit)** (checked 2026-12-16; bkb `bkb_lookup_bip 54`):
  limits legacy signature operations per transaction to 2,500, counting
  `CHECKMULTISIG`/`CHECKMULTISIGVERIFY` preceded by `OP_1`..`OP_16` as 1 to
  16.
- **BIP 325 (signet) and BOLT 2 `chain_hash`** (checked 2026-12-13; bkb
  `bkb_lookup_bip 325`, `bkb_search` BOLT 2): "The genesis block is the same
  for all signet networks"
  (`00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6`), and
  BOLT 2 `open_channel`'s `chain_hash` is usually the genesis hash. BOLT 11's
  signet prefix is `lntbs` (spec 01, External evidence).

### Phoenix and Eclair

- **Single dynamic channel and zero-reserve taproot** (checked 2026-11-15 and
  2026-11-16): Phoenix keeps "a single dynamic channel that is rebalanced
  using splicing" (Optech Newsletter #260, 2023-07-19), and Eclair rejects a
  second channel open when one exists (`ACINQ/eclair#2861`, merged
  2024-09-25). Phoenix started on legacy `option_anchor_outputs` because it
  had no on-chain wallet for fees (`ACINQ/eclair#2753`), later spliced to
  `phoenix_simple_taproot_channel` with `phoenix_zero_reserve`
  (`ACINQ/eclair#3103`, `#3176`), and since `ACINQ/eclair#3186` (2025-10-27)
  holds mobile commitments at 1 sat/vB, relying on package relay, noting that
  mobile wallets without an on-chain wallet to CPFP "may not be able to get
  their commit tx confirmed, but that was already the case before that change
  since the LSP decides the commit feerate".
- **High-feerate HTLC proposal** (checked 2026-11-16; Delving Bitcoin topic
  1453, t-bast, 2025-02-18): proposes zero-fee commitments where the peer also
  signs high-feerate HTLC transactions so a coinless mobile wallet can CPFP
  its commitment through an HTLC; an unresponsive peer with no HTLCs remains
  unsolved with funds not at risk.

### LDK and rust-lightning

- **Current fork pins** (`github.com/amackillop/rust-lightning`, branch
  `wallet-0.3`, based on upstream v0.3.0-rc5; checked 2027-01-02): wallet pins
  `5e6e8039f`, LSP (via LDK Server `3c4a656` / LDK Node `8902f23`) pins
  `8653ce2e1`. Wallet-only additions above `8653ce2e1` change no feature bits
  or wire messages: `ChannelManager::has_pending_inbound_payment`,
  `InboundHTLCStateDetails::AwaitingCommitmentToRemoveFulfill` (fork variant
  253), `UnilateralClose`/`Claim` broadcast tag fixes,
  `ChannelMonitor::{has_payment_preimage, open_bump_claims}` and
  `unconfirmed_holder_commitment` (`5e6e8039f`), the nonlinear
  success probability computed in `f32` (`lightning/src/routing/scoring.rs`;
  penalties can differ slightly from upstream's `f64`), four
  `OutputSweeper`
  commits from upstream PR #5181 (retaining a broadcast sweep until a
  replacement meets LDK's fee rule, plus the fork's fee-bump adjustment) plus
  `SweepFeePolicy`, `SweepFeePercent`, `SweepHoldReason`,
  `OutputSweeper::{with_fee_policy, tracked_spendable_outputs_with_holds}`, the
  unified pure `plan_sweep_step`, and the external-spend `Filter` registration
  and confirmation fix (`43cd6cb25`; spec 03, External evidence),
  `KeysManager::{v2_counterparty_closed_balance_spks,
  sign_v2_static_payment_outputs}`, `ChannelMonitor::get_counterparty_payment_script`,
  in-place `IndexedMap::clear` and `NetworkGraph::clear` plus atomic bounded
  channel insertion (`958953421`), `GraphSyncBounds`/`GraphSyncBoundError`
  with read-only pre-validation, per-entry containment, and in-place
  `replace_network_graph_with_bounds` (`ab5bedbc1`), and
  `BackgroundProcessorOptions::persist_network_graph` with
  `process_events_async_with_options` (`6e32e1fa5`). Commit `4490c9360` on the
  shared fork branch also omits absent `"data": null` fields when serialising
  `LSPSResponseError` (while still accepting them on decode) and adds LSPS2
  service rejection/snapshot and unfunded-close/cancel-funding helpers. Both
  ends share the fork patches: per-splice
  RBF eligibility (`24fb1e247`), contribute-only-to-own-splices, the in-flight
  cap that follows splices (`outbound_max_htlc_value_in_flight_msat` at odd
  TLV `1_000_001`), per-attempt `user_splice_id`,
  `cancel_funding_contributed_for`, `splice_ack`/`tx_ack_rbf` abort cleanup,
  `InterceptedHTLCFailureReason` (`TemporaryChannelFailure`/`UnknownNextPeer`),
  persisted `pending_reestablish_forwards` (odd TLV `1_000_001`),
  `OutboundHTLCStateDetails::AwaitingCommitmentToRemoveSuccess` (variant 253),
  `OutboundJITChannelState::PendingSplice` (tag 253),
  `settled_fee_payment_htlcs` (odd TLV `1_000_001`), `reconcile_on_startup`,
  `accept_underpaying_htlcs` persistence (odd TLV 17 in `LegacyChannelConfig`,
  default false), and broadcasting a splice whose `tx_signatures` a completed
  monitor update releases while funding is unconfirmed.
- **No liquidity ads or on-the-fly funding; dual funding gated** (checked
  2026-11-15 in `v0.2.8`): `lightning` has no `will_fund`, `request_funding`
  or `will_add_htlc`, and dual funding is gated behind `#[cfg(dual_funding)]`
  (`lightning/src/ln/channelmanager.rs:15936`). In `v0.2.8` only, the splice
  acceptor cannot contribute funds (`internal_splice_init` TODO); in
  `lightning` 0.3.0-rc5 `splice_init` calls `resolve_queued_contribution` and
  contributes queued funds as acceptor, which is why the fork carries
  `contribute_only_to_own_splices` (spec 03, External evidence).
  `lightning-liquidity` implements LSPS0, LSPS1, LSPS2 and LSPS5.
- **Splicing feature bit** (checked 2026-11-16; Optech Newsletter #392,
  2026-02-13): LDK #4387 moved splicing from provisional bit 155 (used in LDK
  0.2 and Eclair) to production bit 63 in LDK 0.3.
- **Channel types and commitment feerate checks** (checked 2026-11-16 at LDK
  `v0.2.8` / LDK Node 0.7.1, and 2026-11-26 at `d7a9806` / LDK Node `179b4b2`,
  `5138502`): LDK `v0.2.8` does not support `AnchorsNonzeroFeeHtlcTx`
  (`lightning-types/src/features.rs:87-88`).
  `negotiate_anchor_zero_fee_commitments` is documented as requiring "a
  reserve of onchain funds readily available to bump transactions"
  (`lightning/src/util/config.rs:195-232`). On non-anchor and anchor channels
  `check_remote_fee` (`lightning/src/ln/channel.rs`) force-closes when the
  peer's feerate falls below our estimator's floor (LDK Node 0.7.1 uses
  144-block / 1008-block estimates minus 250 sat/kWu,
  `src/fee_estimator.rs:94-95, 145-151`); on zero-fee commitments any nonzero
  feerate fails. Inference: different fee sources can cause a spurious
  force-close on any type except zero-fee commitments. Enabling
  `negotiate_anchor_zero_fee_commitments` only adds zero-fee commitments to
  accepted types; LDK still accepts `static_remotekey` and
  `anchors_zero_fee_htlc_tx` (default on, `lightning/src/util/config.rs:273`)
  from an opener (`channel_type_from_open_channel`,
  `lightning/src/ln/channel.rs:15857-15899` at `d7a9806`; LDK Node `5138502`,
  `src/config.rs:603-604`, `src/event.rs:2175-2316`).
- **Per-contribution splice depth and `splice_locked` forwarding** (checked
  2026-11-22 at `d7a9806` and `v0.3-rc4` `3c72f35a2` / `f34955afe`, and
  2026-12-02 at branch `0.3` `19d8185` / `1040fee89`): LDK 0.3 splits
  `inbound_splice_min_depth` (no local inputs/outputs) and
  `outbound_splice_min_depth` (local inputs/outputs), both defaulting to 6
  (`lightning/src/util/config.rs:650-665`). Effective depth is the maximum
  over contributing sides (`splice_minimum_depth`,
  `lightning/src/ln/channel.rs:5125-5140`); depth 0 sends `splice_locked`
  immediately on `tx_signatures` (`channel.rs:9854-9910` at `d7a9806`;
  `channel.rs:9926` at `3c72f35a2`). Upstream LDK refuses splice RBF when
  either depth is 0 or the channel opened 0-conf (`is_rbf_compatible`,
  `channel.rs:13423-13429` at `19d8185`, `:13577-13593` at `1040fee89`),
  which the fork's `24fb1e247` relaxes to per-splice RBF eligibility. An HTLC
  is bounded by the minimum over the current funding and every pending splice
  (`get_available_balances`, `channel.rs:14709-14735` at `d7a9806`), and a
  splice promotes only after `splice_locked` both ways
  (`maybe_promote_splice_funding`, `channel.rs:12277-12296`, raising
  `Event::ChannelReady`, `events/mod.rs:1691-1698`), so LDK cannot forward
  past old capacity before both `splice_locked` (at 0-conf, one round trip).
- **Splice state machine and funding tx version** (checked 2026-11-22 at
  `d7a9806` and LDK Node `179b4b2` / `0fc5565`): LDK handles `splice_init`
  automatically, allows splicing zero-fee commitment channels, refuses to
  splice an unusable channel, queues one splice behind an active negotiation,
  and disconnects as acceptor on `splice_init` while a splice is pending. LDK
  defaults `reject_inbound_splices` to true
  (`lightning/src/util/config.rs:1152` at `d7a9806`), and LDK Node sets it to
  false (`src/config.rs:669` at `333f05c`). Both open and splice funding
  transactions are version 2 (`lightning/src/ln/interactivetxs.rs:323` at
  `d7a9806`; LDK Node `create_funding_transaction`, `src/wallet/mod.rs:1919`
  at `0fc5565`, using `bdk_wallet` 3.2.0 default), whereas zero-fee
  commitments are TRUC (v3).
- **In-flight HTLC cap and counterparty reserve** (checked 2026-11-22 at
  `d7a9806` / `9080ec8ed` / main `c1ad32e7c` and LDK Node `5138502`, and
  2026-12-05 at fork `d94367cbb` / LDK Node `681da29`): upstream LDK fixes
  `max_htlc_value_in_flight_msat` at open (default 100% of opening value for
  unannounced channels, `lightning/src/util/config.rs:268`) and clamps the
  opener's stored copy to the opening value (`channel.rs:5321-5324`), capping
  all post-splice HTLCs at the opening value (`sign/tx_builder.rs:769-774`).
  Upstream asks the counterparty for a 1% reserve (min 1,000 sat,
  `MIN_THEIR_CHAN_RESERVE_SATOSHIS`). The fork's `wallet-0.3` (`d94367cbb`)
  stores the peer's cap unclamped, caps it at each funding's value where used,
  advertises `u64::MAX` at 100%, and enforces each funding's value against
  every pending funding. `ChannelDetails::inbound_htlc_maximum_msat` is the
  smaller of our cap and the channel's value less both reserves
  (`get_htlc_maximum_msat`, `lightning/src/ln/channel.rs:2794-2802` at
  `b050555cf`).
- **Intercepted HTLC failures and LSPS2 service splice limitation** (checked
  2026-11-22 at `d7a9806` / `v0.3-rc4` and LDK Node `0fc5565`;
  `lightning/src/ln/channelmanager.rs:7545`,
  `lightning-liquidity/src/lsps2/service.rs:1420-1461`): upstream
  `fail_intercepted_htlc` always fails with `unknown_next_peer` (contrary to
  bLIP-52 §5 and blips#65), and upstream `lightning-liquidity`'s LSPS2 service
  keys `channel_ready` by the buy's `user_channel_id` and maps one buy per
  channel, leaving spliced buys unforwarded until CLTV expiry and unpruned on
  close. Both are patched in the fork's `wallet-0.3`.
- **`accept_underpaying_htlcs` persistence** (checked 2026-11-27 at
  `9080ec8ed` / `d7a9806` and upstream main `6bc009479`): upstream LDK
  persists a channel's config as `LegacyChannelConfig`, which omits
  `accept_underpaying_htlcs` and reads it back as false
  (`lightning/src/util/config.rs:871` at `9080ec8ed`, `:899` at `6bc009479`).
  LDK Node sets the flag only when accepting the channel, so after a restart
  the wallet refuses every payment the LSP skimmed
  (`FinalIncorrectHTLCAmount`, `lightning/src/ln/onion_payment.rs:412-419`).
  The fork's `63710873e` persists it at odd TLV 17 (`config.rs:833, 860`,
  defaulting to false).
- **`to_self_delay` bounds** (checked 2027-01-01 at `1e8a300cc`;
  `lightning/src/ln/channelmanager.rs:3295, 3298`,
  `lightning/src/ln/channel.rs:4366, 5344`): `BREAKDOWN_TIMEOUT` is 144 blocks
  (default `our_to_self_delay`, minimum enforced);
  `MAX_LOCAL_BREAKDOWN_TIMEOUT` is 2,016 blocks (opener caps peer's delay at
  `min(their_to_self_delay, MAX_LOCAL_BREAKDOWN_TIMEOUT)`).
- **Routing fee default and router errors** (checked 2027-01-01 at
  `1e8a300cc`): `RouteParameters` defaults `max_total_routing_fee_msat` to 1% +
  50 sat when unset (`lightning/src/routing/router.rs:935-938`); docs warn
  values below a few sats may spuriously ignore paths
  (`lightning/src/routing/router.rs:928, 1351`). The router reports no route
  without distinguishing fee-limit rejection from insufficient liquidity.
- **RGS client, network graph sizing and `compact-graph`** (checked 2027-01-01
  at `6e32e1fa5`): `lightning-rapid-gossip-sync` records a snapshot's timestamp
  only if the snapshot contains an update (`processing.rs:894-896, 1026`);
  inference: an empty snapshot causes a resync before every send.
  `NetworkGraph::new` pre-allocates 20,000 nodes and 63,000 channels on mainnet
  and none on other networks (`gossip.rs:1799-1836`), which OOMed on a 32 MB
  PSRAM ESP32-P4; `with_capacity` overrides it for new graphs (a graph
  deserialised via `NetworkGraph::read` ignores `network_graph_capacity`, so
  pre-reserved sizing requires `persist_network_graph = false`). Under
  `hashbrown 0.13.2` (`lightning/src/util/hash_tables.rs:137`),
  `reserve_rehash_inner` rehashes tombstones in place rather than doubling
  buckets only while `items + 1 <= capacity / 2`: pre-reserving 28,673 channels
  (65,536 buckets, max load 57,344) and 8,000 nodes (16,384 buckets, max load
  14,336) prevents table doubling under unbounded churn while live counts stay
  at or below 28,671 channels and 7,167 nodes. Fork feature `compact-graph`
  (`c541875f2`, off by default) removes `repr(C, align(32))` /
  `repr(align(128), C)` on `ChannelUpdateInfo` (64 to 40 B) and `ChannelInfo`
  (384 to 216 B on x86_64) without changing TLV serialisation.
- **Zero-fee commitment force-close and fee-bumping mechanics** (checked
  2027-01-01 at `1e8a300cc` and `crates/ldk-engine`; `lightning/src/`):
  - An anchor/zero-fee close emits `BumpTransactionEvent::ChannelClose`
    (`chain/onchaintx.rs:724-738`). Commitment and child are broadcast together
    (`events/bump_transaction/mod.rs:539-545`), and neither is broadcast when
    coin selection fails at the target rate on a zero-fee commitment
    (`:401-418`). The child weighs at most 1,000 vB (`:123, 392`,
    `ln/chan_utils.rs:103`), so many small coins can fail where one larger coin
    succeeds.
  - The event re-fires on each new chain tip (`chain/package.rs:1538-1544`), at
    startup and every 30 s (`lightning-background-processor/src/lib.rs:169,
    1016-1017, 1377-1382`), from a claim saved in the channel monitor
    (`chain/onchaintx.rs:407-411`).
  - Target feerate starts at `tender-ldk-engine`'s 6-block estimate while
    either side's current or previous commitment holds an HTLC or a revoked
    commitment is on chain, and the 12-block estimate otherwise
    (`chain/channelmonitor.rs:3552-3581`,
    `crates/ldk-engine/src/fee_estimator.rs:123-130`). Each bump without a
    higher estimate adds 25%, up to 5x the estimate, and never decreases
    (`chain/package.rs:1618-1647`). `tender-ldk-engine` caps estimates at
    2,000 sat/vB (`crates/ldk-engine/src/fee_estimator.rs:24, 101`), so the
    target can reach 10,000 sat/vB. Inference: the target rises even while the
    wallet has no coins and nothing is broadcast. `tender-ldk-engine` replaces
    this target with its own rate (LDK Node and LDK Server, Close and claim fee
    planner).
  - `tender-ldk-engine` drops `BumpTransactionEvent::ChannelClose` for peers in
    `trusted_peers_no_reserve` (`crates/ldk-engine/src/event.rs:3970-3981`,
    `ldk-node#1219`). For other peers it spends any confirmed unspent coin,
    including locked ones ("may not wait for a funding that is still being
    negotiated", `crates/ldk-engine/src/wallet/mod.rs:5389-5393`), while
    holding back `per_channel_reserve_sats` per channel, 25,000 sat unless set
    (`AnchorChannelsConfig::default()`,
    `crates/ldk-engine/src/config.rs:467, 502, 520-526`; `ldk-server#322`).
    Inference: an empty `trusted_peers_no_reserve` and
    `per_channel_reserve_sats = 0` hold no reserve while still broadcasting
    closes. `tender-ldk-engine` selects close and claim coins itself (LDK Node
    and LDK Server, Close and claim fee planner). Upstream, because BDK marks a
    coin spent once a synced transaction spends it (confirmed or not; `bdk`
    `1028b3f`, `crates/chain/src/tx_graph.rs:1275-1285`), a wallet with only
    one confirmed coin cannot fee-bump or re-broadcast its close once it syncs
    the child (inference).
- **Stale-store close and `channel_reestablish` mechanics** (checked 2027-01-01
  at `1e8a300cc`; `lightning/src/`): a channel monitor force-closes for a sent
  HTLC 3 blocks past expiry or a claimed received HTLC within 36 blocks of
  expiry, unless a funding spend has already confirmed
  (`chain/channelmonitor.rs:377, 390, 6548-6607`). Once dropped by
  `ChannelManager` (`ln/channelmanager.rs:20391`, `OutdatedChannelManager`),
  the peer's `channel_reestablish` is answered with an invalid one "to force
  channel closure" (`ln/channelmanager.rs:14240-14266`),
  on which an LDK peer force-closes (`ln/channel.rs:11164-11170`);
  `panic_on_stale_state` fires only while the channel is still present
  (`:11172-11188`). A claim on a spent output is dropped after
  `ANTI_REORG_DELAY` (`chain/onchaintx.rs:1102-1130`). Inference: a queued
  revoked close loses to an honest LSP's close once that confirms.
- **Signet chain-hash checks** (checked 2027-01-01 at `6e32e1fa5` and
  `rust-bitcoin` 0.32.102): `ChainHash::SIGNET` is the shared BIP 325 genesis
  hash; `ChannelManager` checks only that single chain hash on peer `init`
  (`lightning/src/ln/peer_handler.rs:2335`) and RGS snapshots
  (`lightning-rapid-gossip-sync/src/processing.rs:170-178, 518-527`).

### LDK Node and LDK Server

- **Current fork pins** (`github.com/amackillop/ldk-node` and
  `github.com/amackillop/ldk-server`, both branch `wallet-0.3`; checked
  2026-12-31):
  - **Wallet engine (`crates/ldk-engine`, extracted from `amackillop/ldk-node`
    `6d3123f` on rust-lightning `6e32e1fa5`, checked 2027-01-01)**: based on
    upstream main past `09dc294` plus `ldk-node#1231` (v0.3.0-rc5), direct
    `EventSink` delivery (replacing `EventQueue`), and optional `aws-lc-rs`
    rustls provider (`23d1c3b`, spec 01), trimmed in-repo to Esplora, SQLite/VSS, and
    LSPS2 client (UniFFI, bitcoind, filesystem/postgres stores, LSPS1, LSPS2
    service, probing, forwarding, keysend, HRN/unified, async payments,
    LNURL-auth, and BOLT 12 wrappers removed; `OnionMessenger`,
    `LSPS2Router`, `LSPS2Client`, `PaymentMetadata`, and `PaymentKind` TLV
    compatibility preserved). Carries wallet-only patches
    detailed in specs 01, 03, 04, 05 and 06 and listed in Open questions (Leaving
    the forks): Esplora response limits and raw walk; `sqlite-thin` WAL +
    `FULL` durability (`BuildError::KVStoreDurabilityModeUnsupported`, spec
    04); single-step `VssStore` lazy removals, the `VssStore`
    lease (`LeasePolicy`, `VssStartMode`, `VssLeaseLost`,
    `VssStore::release_if_quiescent`, spec 05), conditional per-key versions,
    the `vss_freshness_manifest` and `FreshnessCell` (spec 06), the VSS
    variants of `BuildError`, `Node::stop_with_quiescence` and
    `Node::quiescent_for_lease_release`, waiting at stop for monitor writes
    instead of cancelling them, applying RGS snapshots on a blocking
    thread, and writing node metrics only for a first-set timestamp or a new
    announcement or pathfinding-scores time (so `Node::status` can report
    older sync times after a restart); `PaymentReceiveFailed`
    (variant 255; checked 2027-01-01: the failure reason stays in memory until
    the event is queued, `crates/ldk-engine/src/event.rs:1436-1445, 3070-3102`,
    so the event reports `Other` after a restart and for later parts of a
    refused multi-part payment, `crates/ldk-engine/src/event.rs:362`), `PaymentReceived` replay deduplication (`emitted_claim_ids`
    at fork TLV `1_000_001`), `inbound_payment_by_hash` /
    `inbound_payments_by_hash` / `payment_by_hash` over one payment-hash
    index, on-chain transaction records in a namespace of their own
    (`Node::{onchain_tx_record, list_onchain_tx_records}`),
    `Error::CorruptPaymentRecord`, outbound
    double-pay reservation with tombstones, attempt numbers/failure reasons
    (fork TLVs `1_000_003`/`1_000_005`), `Node::payment_record`, and
    fail-stop (`NodeError::FailStopped`, `Builder::set_fail_stop_handler`,
    spec 01); `lsps2_offers`, `receive_via_jit_channel_with_offer`,
    `LSPS2Offer::{max_invoice_expiry_secs, allows_to_self_delay}`,
    `Config::our_to_self_delay` (`BuildError::InvalidToSelfDelay`),
    `Error::LiquidityToSelfDelayTooHigh`; `set_gossip_source_rgs_with_config`,
    `set_persist_network_graph`, `Error::GossipUpdateBoundExceeded`,
    `RgsSyncStatus`, `Node::sync_rgs`, `Error::RouteNotFound`,
    `set_network_graph_capacity`,
    `NetworkGraph::{node_count, channel_count}`,
    `Bolt11Payment::{estimate_routing_fee, estimate_routing_fee_using_amount}`;
    and splice/on-chain APIs (`splice_in_with_inputs`, `Event::SpliceDiscarded`
    variant 249, `splice_request_pending`, `splice_out_rounds`,
    `bump_splice_out_fee`, `input_owners` lock accounting and rebuild,
    prepared-replay refusal of locked inputs and open bump-claim inputs,
    early classification of pending bump records, ordered completion of
    interrupted on-chain syncs, `ChannelCloseUnresolved` on prepared sends and
    bumps, a pinned bump recipient, amount and fee-rate bounds,
    `Event::PaymentReceived`'s `claim_id` (fork TLV `1_000_001`),
    broadcast-time splice application and `self_role` provenance,
    `prepared_onchain_txs` namespace and prepare/broadcast/RBF APIs,
    `ChannelClosed` extra fields, `tx_wallet_delta`, sweeper prevouts in
    wallet graph, read-only send and splice-out estimates, 25 sat/kWu on-chain
    send floor, `Node::onchain_fee_estimates`, and the +2 sat/kWu splice bump
    RBF margin, spec 03),
    `EventSink` / `EventCommit` / `Node::set_event_sink` /
    `decode_legacy_event_queue` / `Node::{is_claim_committed,
    is_claim_committed_async, is_channel_close_committed,
    inbound_payment_by_hash_async, payment_record_async}`
    / `OnchainPayment::{committed_tx_statuses, prepared_onchain_tx_async}`,
    `Node::has_open_bump_claims`,
    `Node::close_bump_status` (`CloseBumpFundingNeeded`),
    `CloseChannelError` and
    `Node::{close_channel_detailed, force_close_channel_detailed}`
    (`src/lib.rs`, `src/close_channel.rs`), recording and input reservation for
    wallet-funded bump transactions, a close and HTLC claim fee planner
    (`CloseBumpConfig`, with no-change burn ceilings and unpromoted
    splice-round pre-emption), a `lib`-only `crate-type` build (`3f12d31`,
    avoiding unused `staticlib`/`cdylib` artefacts), and a
    `bdk_wallet = "=3.2.0"` pin (avoiding a
    3.2.1 regression that breaks 8 upstream wallet unit tests). Also
    `Node::sweep_v2_static_remote_outputs`, which scans the Esplora server for
    the static `to_remote` scripts and stores each signed sweep before
    broadcasting it (`src/wallet/static_remote_sweep.rs`), and two inbound
    channel settings, both off by default:
    `Config::inbound_channel_peer_allowlist` and
    `Config::zero_fee_commitments_policy`. A refused request is failed with
    `force_close_broadcasting_latest_txn` on its temporary channel id before
    acceptance (`src/event.rs`, `src/inbound_channel_policy.rs`).
    `RequiredForInbound` negotiates zero-fee commitments whatever
    `enable_zero_fee_commitments` says and stops offering
    `option_anchors_zero_fee_htlc_tx`, for outbound opens too
    (`src/config.rs`).
  - **LSP LDK Server (`3c4a656`, pinning LDK Node `8902f23` on rust-lightning
    `8653ce2e1`)**: built with `experimental-lsps2-support`; exposes
    `enable_zero_fee_commitments`, `disable_client_reserve`
    (`create_channel_to_trusted_peer_0reserve`),
    `contribute_only_to_own_splices` (default `true`), required
    `existing_client_buys` (`"splice_or_open"`, `"splice_or_fail"`, or
    `"open"`, refusing `client_trusts_lsp` with `"splice_or_fail"`), and
    `inbound_splice_min_depth` under `[liquidity.lsps2_service]`. LSP-only
    splices on client channels lock at 0 with no key;
    `inbound_splice_min_depth` (default 6) covers splices the client
    contributes to, while non-client channels keep LDK's default 6
    (`docs/configuration.md:274-278`). Drops `[electrum]` and refuses it at
    load (`config.rs:766, 1080-1230`).
- **Close and claim fee planner** (checked 2026-12-30 at `b89878f`):
  - `Builder::set_close_bump_config` takes `CloseBumpConfig
    { max_fee_rate_sat_per_kwu: Option<u32>,
    allow_above_limit_for_claimed_htlcs: bool }`, by default `None` and `true`
    (`src/builder.rs`, `src/wallet/close_bump/planner.rs`). A limit under 253
    sat/kWu is raised to 253.
  - Its estimates are `UrgentOnChainSweep` (6 blocks), `OutputSpendingFee`
    (12) and `ChannelCloseMinimum` (144) (`src/wallet/close_bump/mod.rs`,
    `src/fee_estimator.rs`).
  - `plan_channel_close` and `plan_htlc_resolution` apply the ceilings, the 25%
    step, the BIP 125 floors and the low-coin fallback that Fee limits
    describes. A timeout claim waits while it would take coins that a preimage
    claim needs. A later preimage claim waits for an earlier one in the same
    way until it is 12 blocks from expiry (`planner.rs`).
  - A keyed-anchor close with no affordable coin broadcasts the commitment
    alone. A zero-fee commitment waits unless its actual fee already meets
    the relay and replacement floors (`planner.rs`).
  - Coin selection excludes the locks of opens, of unknown owners, of locked
    rounds and of rounds on another funding output, and allows unsigned
    reservations (`signed_or_unattributed_locked_outpoints`,
    `src/wallet/input_owners.rs`). Unpromoted splice rounds on the closing
    channel are exempted from canonical-spender rejection
    (`eligible_bump_utxos`, `src/wallet/close_bump/mod.rs`) and their
    unconfirmed fees enter the replacement floor (`compute_conflicting_rounds`,
    `src/wallet/close_bump/mod.rs`; `replacement_floors_combined`,
    `src/wallet/close_bump/planner.rs`).
  - `Node::close_bump_status` returns `Option<CloseBumpFundingNeeded>`
    (`min_sat`, `recommended_sat`, `unconfirmed_coins_sat`) read-only from
    open bump claims, monitor state, fee estimates, and eligible wallet UTXOs,
    using the planner and closed-form weight and fee arithmetic without
    mutating wallet state
    (`src/lib.rs`, `src/wallet/close_bump/{mod,planner}.rs`).
- **Why pinned past LDK Node 0.7.x** (checked 2026-11-16 and 2026-11-22):
  LDK Node 0.7.1 lacks zero-fee commitments (`ldk-node#987`), classified splice
  records (`ldk-node#930`), per-contribution splice depths (`ldk-node#1231`),
  and outpoint locks (`ldk-node#1037`, merged as `a99d50c` using `bdk_wallet`
  3.0+ outpoint locks from `bdk_wallet#259`, locking funding/splice inputs
  from confirmed coins only and running `unlock_unreferenced_outpoints` at
  startup to close the crash window).
- **LSPS2 client, fee checking and event ordering** (checked 2026-11-23,
  2026-12-08, 2026-12-21 at `1567da0`):
  - Upstream `ldk-node#999` moved LSPS2 fee policy to
    `Config::lsps2_max_total_lsp_fee_limit_msat` (no proportional cap yet) for
    background BOLT12 receives; upstream `receive_via_jit_channel` hides
    quotes behind fieldless `Error::LiquidityFeeTooHigh` /
    `LiquidityRequestFailed`, and upstream queues no event when a skimmed-fee
    check fails.
  - The fork's `lsps2_offers` returns the unfiltered menu and
    `receive_via_jit_channel_with_offer` buys the chosen offer (neither
    retries), computing `opening_fee` via `lightning-liquidity`'s
    `compute_opening_fee`
    (`checked_mul(proportional).div_ceil(1_000_000).max(min_fee_msat)`),
    rejecting fees over the configured total or amount and offers violating
    `allows_our_to_self_delay` (`LiquidityToSelfDelayTooHigh`), and storing
    the fee as `max_total_opening_fee_msat` in invoice metadata. On arrival,
    overcharges fail back as `ExcessiveSkimmedFee` and any skim on a
    channel-routed invoice fails back as `UnexpectedSkimmedFee`
    (`crates/ldk-engine/src/event.rs:2196-2235`, checked 2027-01-01).
  - LDK Node updates its payment store before queuing `PaymentReceived`,
    `PaymentSent`, and `PaymentFailed`, and the fork's `PaymentReceiveFailed`
    covers all inbound refusal paths (skimmed fees, unknown preimage/hash/TLV,
    circular/duplicate). Inference: reading the store on each event observes
    every settlement and failure without polling.
- **LSPS2 service coin check, over-provisioning and fee schedules** (checked
  2026-12-06, 2026-12-08, 2026-12-16):
  - LDK Node's LSPS2 service (`8902f23`) answers `get_info` from configured
    `max_payment_size_msat` and checks spendable coins (less anchor reserve)
    only when the payment arrives, failing it back with
    `temporary_channel_failure` on shortfall
    (`src/liquidity/service/lsps2.rs:1294-1302`). It sizes opens and splices
    to `amt_to_forward_msat` plus `channel_over_provisioning_ppm`.
  - LDK Server's sample config (`contrib/ldk-server-config.toml:122, 128` at
    `ba5c446`) sets `channel_opening_fee_ppm = 1000` and
    `min_channel_opening_fee_msat = 10_000_000` (10,000 sat).
  - The staging LSP (mutinynet, checked 2026-12-16) still runs LDK Server
    `ba5c446` (not the pinned `3c4a656`) and serves one menu entry:
    `min_fee_msat = 0`, `proportional = 10_000`, `min_lifetime = 4320`,
    `max_client_to_self_delay = 1440`, `min_payment_size_msat = 1_010_102`,
    `max_payment_size_msat = 250_000_000`, `valid_until` 48 h, and observed
    over-provisioning of 1,000,000 ppm.
- **RGS in LDK Node** (checked 2027-01-01 in `crates/ldk-engine/src/gossip.rs`
  and `builder.rs`): `start` spawns a background RGS sync immediately and
  every hour (`RGS_SYNC_INTERVAL`), with a 5 s default download timeout
  (`RGS_SYNC_TIMEOUT_SECS`) and 15 MiB default body cap
  (`RGS_SNAPSHOT_MAX_SIZE`, both overridden by
  `set_gossip_source_rgs_with_config`; a full mainnet snapshot took 9 to 68 s
  over Wi-Fi on an ESP32-P4, measured 2026-11-17), ignores peer gossip
  (`IgnoringMessageHandler`), and only logs background sync failures.
  `Node::sync_rgs` waits on an in-flight sync and returns its outcome
  (`NotRunning`, `GossipUpdateTimeout`, `GossipUpdateBoundExceeded`,
  `GossipUpdateFailed`).
- **LSPS5 integration** (checked 2026-11-16): tracked in open `ldk-node#993`
  (`Node::liquidity().lsps5()` client, service holding HTLCs to an offline
  private channel for up to 10 s).

### Esplora and BDK

- **Electrum dropped; Esplora sync split** (checked 2026-12-14 at LDK Node
  `7baa665` / `ldk-node#1278` merged 2026-12-09): upstream dropped Electrum
  because protocol <= 1.6 queries only by script (unbounded history growth),
  pending v1.7 `blockchain.outpoint.*`. Over Esplora, LDK's Lightning sync
  queries by txid and outpoint (`get_merkle_block`, `get_output_status`,
  spending txid; `lightning-transaction-sync/src/esplora.rs:293-356`), whereas
  `bdk_esplora` still queries on-chain history by script
  (`/scripthash/<hash>/txs`, 25 txs/page from page 1 on every sync;
  `bdk_esplora` 0.22.2 `src/async_ext.rs:302-340`, `esplora-client` 0.12.3
  `src/async.rs:490-493`), aborted by LDK Node after 60 s
  (`DEFAULT_BDK_WALLET_SYNC_TIMEOUT_SECS`). Blockstream `electrs`
  `a5e1bd6ed` fails a page scanning more than `history_scan_limit` rows
  (default 100,000) with `TooBigHistory`. With no server configured, LDK Node
  defaults to `https://blockstream.info/api`.
- **Esplora JSON expansion and prevout ceilings** (derived 2026-12-16 and
  2026-12-18, not measured): Blockstream `electrs` `a5e1bd6ed` includes P2WSH
  `inner_witnessscript_asm` (`src/rest.rs:231-238`), expanding a 1-byte opcode
  like `OP_1NEGATE` to ~18 bytes of JSON (~6.9 MB JSON for a ~0.39 MB standard
  tx under Bitcoin Core v32.1 `MAX_STANDARD_TX_WEIGHT` 400,000 WU and
  `MAX_STANDARD_P2WSH_SCRIPT_SIZE` 3,600 B). Raw transactions are bounded by
  consensus at 4,000,000 B. `bdk_esplora` uses `try_collect`, so one failed
  script fails the whole sync. For prevouts, standard outputs (`IsStandard`,
  Bitcoin Core v32.1 `src/policy/policy.cpp:80-98`) are at most a 201-byte
  1-of-3 uncompressed bare multisig (3 legacy sigops, max 833 under 2,500
  `MAX_TX_LEGACY_SIGOPS`). At 400,000 WU (>= 164 WU per input -> <= 2,439
  inputs), the weight-only ceiling is 329,388 B under `esplora-client`'s
  per-tx counter (`44 + script.len()`) and 651,180 B under its 64-bit page
  counter (including Vec doubling from 2,048 to 4,096 72-byte slots; realistic
  signature max ~0.40 MB held / 0.55 MB doubling -> ~41 txs per 16 MiB). The
  library therefore enforces a 640 KiB (655,360 B) per-tx floor, page >=
  per-tx, and `tender-ldk-engine` clamps `onchain_wallet_sync_concurrency` to
  1..=64 (`crates/ldk-engine/src/config.rs:182, 831-836`, checked 2027-01-01).
- **Esplora bounds and raw-walk forks** (checked 2027-01-01 at
  `crates/ldk-engine`): `github.com/amackillop/rust-esplora-client` branches
  `bounds-0.12` (`1dcd91d`, on v0.12.3: `max_redirects`,
  `max_raw_response_size`, `max_response_size`, `max_error_message_len`,
  `max_history_prevout_bytes`, `max_history_page_prevout_bytes`, streamed
  `read_history`) and `bounds-0.13` (`6ad2278`, on v0.13.0: first four);
  `github.com/amackillop/bdk` branch `esplora-raw-walk` (`1028b3f`, on
  0.22.3: `TxSource::Raw`, `full_scan_with_source`, `sync_with_source`,
  `ScanResponse::prevouts_dropped`, plus matching `bdk_chain` and `bdk_core`).
  `tender-ldk-engine` forwards all six `response_limits` fields to the on-chain
  client (`bdk_client_builder`, `crates/ldk-engine/src/chain/esplora.rs:674`)
  and only the first four (`max_redirects`, `max_raw_response_size`,
  `max_response_size`, `max_error_message_len`) to the Lightning client
  (`ldk_client_builder`, `crates/ldk-engine/src/chain/esplora.rs:702`). Under
  `EsploraTxSource::Raw`, script history (`scripthash_history`) and summaries
  (`get_tx_summary`) stream without `max_response_size`, raw txs use
  `max_raw_response_size`, and `max_response_size` bounds only fixed-shape or
  logarithmic endpoints (`/blocks` ~4-6 KiB, `/block-height/:h`,
  `/tx/:txid/outspend/:vout`, `/fee-estimates`, `/blocks/tip/hash`,
  `/block/:hash/header`, `/block/:hash/status`, `/tx/:txid/merkleblock-proof`
  <= ~1.3 KiB hex), justifying the 64 KiB floor on `with_max_response_bytes`.
  `submit_package` in `1dcd91d` (`src/async.rs:421-449`) does not apply
  `max_response_size` to its 2xx body.
- **Blockstream `electrs` package relay and pin** (checked 2027-01-01):
  `electrs` serves `POST /txs/package` forwarding to `submitpackage` since
  `5e36b935a` (`src/rest.rs:1686-1743`). With zero-fee commitments on,
  `tender-ldk-engine` submits a dummy TRUC package at start (404 ->
  `ChainSourceNotSupported`, other error -> `ConnectionFailed`;
  `crates/ldk-engine/src/chain/esplora.rs:150`).
  Blockstream `electrs` README at `503b740` states "Bitcoin Core (no `txindex`
  needed)" and its `doc/usage.md` runs bitcoind with `-txindex=0 -prune=0`.
  `electrs` `503b740` segfaulted on startup compaction with system RocksDB
  10.10.1 (requiring bundled RocksDB) and aborted on a `Mempool::remove` edge
  assertion fixed upstream in `919fed6bf` (included in `a5e1bd6ed`).
- **Esplora deprecation risk** (checked 2026-12-15): TheBlueMatt noted
  dropping old Esplora once a replacement spec exists
  (`bitcoindevkit/rust-esplora-client#238`, 2026-10-26), and tnull started an
  rbitcoin chain-source branch for LDK Node (`ldk-server#310`, 2026-10-29).

### Bitcoin Core, signet and rbitcoin

- **Bitcoin Core v29+ and RPC security** (checked 2026-11-16 and 2026-12-15):
  LDK Node refuses zero-fee commitments on bitcoind older than v29 ("v26 first
  shipped the `submitpackage` RPC, but we need v29 to relay ephemeral dust",
  `src/chain/bitcoind.rs:250-254` at `ef03aee`, `:173-177` at `179b4b2`;
  Bitcoin Core's own release notes not yet checked directly). Both LDK Node's
  bitcoind RPC and REST modes require RPC credentials (`src/builder.rs:468-516`
  at `514904c`). Bitcoin Core's `doc/JSON-RPC-interface.md` (at `9344403`)
  warns that valid RPC credentials grant significant control over the node and
  accessible filesystem, that `-rpcwhitelist` is not a robust multi-user
  security boundary, and never to expose RPC to the public Internet.
- **rbitcoin** (checked 2026-11-23): v0.9.2 (`85b591a`, MIT OR Apache-2.0,
  unsigned release, pure-Rust consensus, AI-written first-party code) rejects
  nVersion 3 transactions over RPC (`rpc_tx_version_nonstandard`), rejects
  0-sat P2A outputs as dust over P2P and Electrum `broadcast_package`, and
  reports fixed `getnetworkinfo.version = 190000` (below LDK Node's v29 gate).
  Default mainnet milestone skips scripts below Core 32.1's assumevalid block
  when two headers match (`--milestone 0` and signet check all scripts).
  Master `c616c42` adds TRUC/ephemeral spends (#1407), v3 RPC submit (#1160),
  and `--rpc-client-version` (#1159), but remains pre-1.0.

### Rapid Gossip Sync server

- **`rapid-gossip-sync-server`** (pin `3980d6e`, MIT OR Apache-2.0, built on
  `lightning` 0.1; checked 2026-12-06): stores gossip in PostgreSQL, verifies
  announced channel funding via bitcoind REST (`src/verifier.rs:85-103`), and
  connects to `LN_PEERS` (defaulting to a mainnet node when unset). Takes its
  first snapshot after a 5 s quiet window (<20 messages) once an announcement
  and >1 update are seen (`src/tracking.rs:123`), then only on multiples of
  `RAPID_GOSSIP_SYNC_SERVER_SNAPSHOT_INTERVAL` (default 3 h;
  `src/snapshot.rs:25-61`). A channel enters a snapshot only after an
  announcement and an update in each direction (`src/lookup.rs:135`). Writes
  static `symlinks/v2/<timestamp>.bin` (`0.bin` full graph; LDK Node fetches
  `<url>/<timestamp>`) and does not serve HTTP itself.

### Other forks and dependencies

- **`vss-client-ng`** (`github.com/amackillop/vss-client`, branch `wallet-0.6`
  `e724f4f` on 0.6.0, pinned by `crates/ldk-engine`; checked 2026-12-31): adds
  the four lease RPCs and the `lease_epoch` and `key_seq` fields, caps response
  bodies at 16 MiB by default, maps headerless HTTP 429/500/502/503/504
  responses to `InternalServerError` so retries proceed, and depends on the
  `bitreq` fork below.
- **`bitreq`** (`github.com/amackillop/corepc`, branch `keep-alive-0.3.8`
  `a3c8aa8` on 0.3.8; checked 2026-12-30): HTTP/1.1 connection reuse with a
  5 s idle limit, and a separate cap on error response bodies.
  `vss-client-ng` and our workspace `[patch.crates-io]` both name it
  `rev = "a3c8aa8"`; Cargo builds a second `bitreq` for another spelling of
  the same commit.
- **`vss-server`** (`github.com/amackillop/vss-server`, branch `wallet-lease`
  `6b123c1` on upstream `4063706`; checked 2026-12-30): adds the lease tables,
  the four lease RPCs, write fencing, byte limits on `user_token`, `store_id`
  and keys (`impls/src/postgres_store.rs`), HTTP keep-alive, and `405` with
  `Allow: POST` on the lease routes (`server/src/vss_service.rs`). This repo
  does not build or deploy it.
- **`bitcoin-payment-instructions`**
  (`github.com/amackillop/bitcoin-payment-instructions`, branch `wallet-0.3`
  `50562a8` on Forgejo `main` `9761188` / 0.9.0-rc1; checked 2026-12-21):
  carries nine patches offered upstream on separate branches (BIP 321
  amountless fallback, `WrongNetwork` naming found network, URI `amount=`
  binding addressless methods, skipping LNURL override on `bitcoin:` URIs,
  case-insensitive hex escapes in `pop`, percent-decoded query keys, fragment
  ending `bitcoin:` query, refusing `req-label`/`req-message`, and dropping
  browser-opening `pop`; spec 01, External evidence).
- **`cargo-hakari` 0.9.39 and `lightning` feature unification** (checked
  2026-12-21 at tag `cargo-hakari-0.9.39`): `cargo-hakari` unions a member's
  non-default features into the workspace-hack, and `cargo hakari verify`
  fails on any dependency built with two feature sets (`hakari` 0.18.0,
  `src/verify/mod.rs:41-60`). Keeping `lightning` in `traversal-excludes`
  prevents unifying `tender-node`'s `compact-graph` into every build, and
  `verify` honours that exclude (`src/hakari.rs:382-393`). The exclude entry
  requires an explicit `version` because `guppy` 0.19.0 defaults omitted
  versions to `VersionReq::STAR` (`src/graph/summaries/package_set.rs:235-236`),
  which matches no prerelease (`lightning` is `0.3.0-rc5`). Because hakari
  then omits `lightning` from the workspace-hack, the workspace-hack lists
  `lightning` with `features = ["dnssec", "std"]` (`dnssec` is the feature
  `bitcoin-payment-instructions` turns on) so members reaching `lightning` only
  through `tender-ldk-engine` do not compile `lightning` and `tender-ldk-engine`
  a second time.
- **`orange-sdk`** (checked 2026-11-15 at `main` `4acb3bc`): not on crates.io
  (last tag `v0.1.0-alpha.1`, 2025-09-15); builds Spark with `spark_config:
  None`, wiring it to hosted operators on every network.
- **`RUSTSEC-2026-0543` (`chrono` unmaintained)** (checked 2026-11-17):
  informational advisory with no patched version. Pulled in only by LDK Node
  (log timestamps) and `lightning-liquidity` (LSPS0 timestamps). Ignored by ID
  in `deny.toml` and banned under any other parent until LDK drops `chrono`.
- **`RUSTSEC-2026-0459` (bundled SQLite in `rusqlite < 0.41`)** (checked
  2026-12-16): avoided by switching LDK Node's SQLite store to `sqlite-thin`
  on patched SQLite (spec 04, External evidence).

## Open questions

- **The LSP's patches.** The splice branch of the LSPS2 service, which
  ldk-node#763 tracks and which is gated on lightning/blips#65. Settled when
  it lands in LDK Node. The LSP carries its own patch until then.
- **The in-flight cap across splices.** Upstream LDK fixes each end's
  `max_htlc_value_in_flight_msat` at the opening value, so a splice adds
  capacity no payment above that value can use. The rust-lightning patch the
  wallet and the LSP carry (Boundaries & constraints) lets a cap of 100%
  follow each funding, and is offered upstream, where whether `u64::MAX` at
  100% is LDK's default or an option is the maintainers' question. A cap below
  100% stays fixed at a share of the opening value. A cap of 100% needs no
  message change, since BOLT 2 sets no upper bound on the cap (External
  evidence). Settled, for a cap below 100%, by a BOLTs proposal for a TLV on
  `splice_init` and `splice_ack` carrying each side's cap for the new funding,
  so that any two nodes agree on it.
- **`min_lifetime` across a splice.** blips#65 does not say whether a splice
  renews the channel's `min_lifetime` for the whole balance or only for what
  it adds. tnull's review asks the same (External evidence). The wallet
  depends on neither. Settled by blips#65's text.
- **The liquidity-fee limit on a BOLT12 receive.** LDK Node builds a BOLT12
  invoice in the background and chooses its quote itself, holding it to the
  amount and the node's configured total (External evidence). The wallet sets
  no total by default, so a BOLT12 receive could pay the LSP up to its whole
  amount. The wallet makes no offers yet. Settled before it does, by a
  proportional cap in LDK Node beside the total, as jkczyz proposed in
  ldk-node#999.
- **A close from a stale store.** A force-close the user asks for is refused on
  an unproven store, but nothing holds back a close LDK queues on its own from
  a rolled-back or restored one once the wallet has coins (Failure modes).
  Settled, before mainnet, by whether the wallet pays for a close only from a
  store it can show is fresh (spec 06).
- **Claiming a received payment without coins.** If the LSP goes silent
  holding a payment the wallet has claimed, the wallet must confirm its
  commitment and its HTLC-success transaction before the payment's expiry.
  t-bast's proposal has the LSP also sign HTLC transactions at a high
  feerate, so the wallet can pay for its own child transaction from an HTLC
  (Delving Bitcoin 1453). Both ends are ours, so it can ship before it is a
  bLIP. Settled by a spec for force-closes, and by whether LDK can carry the
  extra signatures.
- **Leaving the forks.** The wallet extracts the fork's LDK Node `6d3123f` into
  the internal `crates/ldk-engine` crate on rust-lightning `5e6e8039f`, and the
  LSP runs its `8902f23` on rust-lightning `8653ce2e1` (both on branch
  `wallet-0.3`), through LDK Server `3c4a656`. The
  wallet also takes esplora-client, bdk_esplora, bitreq, vss-client-ng and
  bitcoin-payment-instructions from forks (External evidence). Settled when
  the upstream projects take the following:
  - Upstream rust-lightning takes `ChannelManager::has_pending_inbound_payment`,
    `InboundHTLCStateDetails::AwaitingCommitmentToRemoveFulfill` (variant 253),
    the commitment and HTLC claim broadcast tag fixes, the `ChannelMonitor`
    preimage, open-claim and unconfirmed holder commitment queries, PR #5181's sweeper
    commits with the fork's fee bump of a batch holding an uneconomic input,
    `SweepFeePolicy`, `SweepFeePercent`, `SweepHoldReason`,
    `OutputSweeper::{with_fee_policy, tracked_spendable_outputs_with_holds}`,
    and the `OutputSweeper` external-spend `Filter` registration and
    confirmation fix,
    the in-flight cap following splices
    (`outbound_max_htlc_value_in_flight_msat` at odd TLV `1_000_001`), and the
    splice-in and LSPS2 commits (per-attempt `user_splice_id`,
    `cancel_funding_contributed_for`, `InterceptedHTLCFailureReason`,
    `pending_reestablish_forwards` at odd TLV `1_000_001`,
    `OutboundHTLCStateDetails::AwaitingCommitmentToRemoveSuccess` at variant
    253, `OutboundJITChannelState::PendingSplice` at tag 253, and
    `settled_fee_payment_htlcs` at odd TLV `1_000_001`), the `KeysManager`
    static `to_remote` script list and sweep signing, the public
    `get_counterparty_payment_script`, `NetworkGraph::clear` and bounded
    partial announcements, `GraphSyncBounds` and
    `replace_network_graph_with_bounds`, and
    `BackgroundProcessorOptions::persist_network_graph`.
  - Upstream LDK Node takes `ldk-node#1231`, `PaymentReceiveFailed`,
    direct `EventSink` delivery (`EventSink`, `EventCommit`,
    `Node::set_event_sink`), the open-claim query, bump transaction recording
    and reservation, the close and claim fee planner,
    `Node::close_bump_status` with `CloseBumpFundingNeeded`,
    `SweepConfig` with `NodeBuilder::set_sweep_config` and
    `PendingSweepBalance::PendingBroadcast { hold, .. }`,
    `CloseChannelError` with `Node::{close_channel_detailed,
    force_close_channel_detailed}`, 25 sat/kWu on-chain send floor,
    `Node::onchain_fee_estimates`, and the +2 sat/kWu splice bump RBF margin,
    `Event::SpliceDiscarded` (variant 249, `FundingTxCandidate.user_splice_id`
    at fork TLV `1_000_001`), `Node::splice_in_with_inputs`,
    `Node::splice_request_pending`, the splice min-depth knobs, the LSPS2
    splice-in service with its advertised-cap planner,
    `set_gossip_source_rgs_with_config`, `set_persist_network_graph`,
    `Error::GossipUpdateBoundExceeded`, `RgsSyncStatus`, `sync_rgs`,
    `RouteNotFound`,
    `lsps2_offers`, `receive_via_jit_channel_with_offer`,
    `LSPS2Offer::allows_to_self_delay`, `NetworkGraph::{node_count,
    channel_count}`, `SqliteStore`'s verified WAL + `FULL` durability,
    `PaymentReceived` replay
    deduplication (`StoredPaymentDetails` `emitted_claim_ids` at fork-private
    odd TLV `1_000_001`, upstream `11`),
    applying own splice rounds to the on-chain wallet at broadcast with
    outputs unspendable until synced, the outbound send reservation with
    attempt number and failure reason (odd TLVs `1_000_003` and `1_000_005`),
    tombstones, `Node::payment_record`, the fail-stop (`NodeError::FailStopped`,
    `Node::fail_stop`, `Builder::set_fail_stop_handler`, `FailStopRecord`, and
    the `InputOwnersWrite`, `OwnedLockWrite` and `WalletFlush` operations),
    `input_owners` lock accounting (`Owner` variants 252 to 255, fields at
    fork TLVs `1_000_002` up) with rebuild-on-loss, failed build on unread
    record and `Node::input_owners_report`, `Node::splice_out_rounds` with
    splice-watch ids (fork TLV `1_000_001`), competing-spend settlement event,
    cancelling unfollowable splice-outs, `InsufficientFunds` from max
    splice-out, no splice-watch lock across store writes, concurrent claimable
    payment lookups, single-step `VssStore` lazy removals and single-tx
    `SqliteStore` lazy removals, reporting failed splices only after save,
    single-request splice-out round signing, `Node::inbound_payment_by_hash`
    and its pre-`claim_funds` barrier, `Node::inbound_payments_by_hash` and
    `InboundPaymentBatchItem`, `Event::PaymentReceived`'s `claim_id`, refusing
    locked inputs and open bump-claim inputs on prepared replay, early
    classification of pending bump records, ordered and abort-safe completion of
    on-chain syncs (with settled entries removed only once persisted and
    unreadable pending sends never evicted), `Error::ChannelCloseUnresolved`,
    the pinned recipient on `prepare_bump_fee_rbf`, the send amount and
    fee-rate bounds, `Error::CorruptPaymentRecord` on
    `payment_record` and `inbound_payment_by_hash`, `Event::ChannelClosed`'s
    `last_local_balance_msat` and `channel_funding_txo`,
    `OnchainSyncedTx::payment_id`, `OnchainPayment::tx_wallet_delta`, sweeper
    prevouts in the wallet graph, `Bolt11Payment::{estimate_routing_fee,
    estimate_routing_fee_using_amount}`, `OnchainPayment::{list_unspent,
    tx_status, max_send_amount, best_block_height, prepare_send_to_address,
    prepare_send_all_to_address, prepare_bump_fee_rbf, prepared_onchain_tx,
    broadcast_prepared_onchain_tx}`, `DirectBumpOutcome`,
    `PreparedBroadcastOutcome`, `Node::bump_splice_out_fee`,
    `SpliceBumpOutcome`, `bump_fee_rbf`'s `CreateTxError::CoinSelection` to
    `InsufficientFunds` fix, the `prepared_onchain_txs` KV namespace (fork
    TLVs `1_000_002` up, kind variants `253` to `255`) with
    `FailStopOperation::{PreparedOnchainTxWrite, PreparedOnchainTxPersist}`,
    `UnspentOutput::is_internal`, `Event::OnchainWalletSynced` (`txs` at odd
    TLV 5), broadcast-time `self_role` provenance facts, `min_confirmations`
    on direct sends, and `EsploraSyncConfig`'s response limits and raw walk
    (once esplora-client and bdk_esplora take theirs),
    `Node::sweep_v2_static_remote_outputs` with its `static_remote_sweeps` KV
    namespace, `inbound_channel_peer_allowlist` and
    `zero_fee_commitments_policy`.
  - Upstream rust-lightning takes the `f32` success probability, upstream LDK
    Node, `vss-client` and `vss-server` take specs 05 and 06's patches, and
    upstream `corepc` takes the `bitreq` changes.
  - Upstream LDK Server pins a revision with all of it and reads those
    settings.
  - Migration: either end's move needs its event queue drained first (variants
    249, 251, 253 and 255) and no in-flight splices or pending reestablish
    forwards serialised under fork-only TLV types. A revision that renumbers
    non-upgradable `Owner` cannot decode `input_owners`; one with the rebuild
    starts and holds every lock for an unknown reason (spec 03, Failure modes),
    requiring no prior migration, whereas one without the rebuild needs the
    key migrated. `rust-lightning`'s `compact-graph` (`c541875f2`) is carried
    for an embedder, not for the wallet, so the wallet can leave the forks
    without it by dropping `tender-node`'s `compact-graph`.
- **Recovery from the seed alone.** Channel state cannot be rebuilt from the
  seed. Which backup the wallet keeps (LDK peer storage with the LSP, a
  static channel backup, or a copy of the state elsewhere), and what a user
  with only the seed recovers, needs its own spec.
- **A quote the LSP cannot fund.** The LSP's quote allows any amount up to its
  configured maximum whatever coins it holds (External evidence), so a receive
  can get an invoice whose payment is failed back. Settled by an LDK Node
  service that quotes at most what its spendable coins fund after
  over-provisioning, the anchor reserve and the funding fee. Its costs: two
  buys within one quote's `valid_until` can still overcommit, and any peer
  allowed to ask learns roughly the LSP's spendable balance.
- **Micropayments.** The LSP sets `min_payment_size_msat` at what an open or
  a splice can pay for, and a receive that needs inbound cannot buy it below
  that (bLIP-52 §2). A trust-minimised backend for small amounts, Spark or
  Ark, could take those, as orange-sdk does with Spark. Settled by its own
  spec, under this spec's rule that the LSP is the wallet's only counterparty,
  or by changing that rule.
- **The notification delivery service.** Who runs it, and what it and the
  mobile OS's push service learn: the LSP's node ID and when payments arrive,
  at least. bLIP-55 asks for push payloads encrypted to the client, and warns
  that an open-source client's webhook URL scheme is public, so the URL must
  be one only the client could have made (a client signature over the LSP node
  ID, or a random 256-bit token). Settled by the mobile surface's spec.
- **How long the LSP holds an incoming payment for a waking wallet.** Long
  enough for a phone to wake and connect, short enough not to hold up the
  payer. LDK Node's open LSPS5 PR holds it up to 10 seconds. Settled by
  measuring wake-to-connect on the target phones.
- **Trust settings.** Which rows of "What the defaults trust" a user can move
  toward less trust, and whether a surface's defaults differ. Inference: an
  always-on daemon can afford gossip from peers and a chain source of its own,
  where a phone cannot. Settled per row, by the spec that owns it, when a
  surface asks.
- **Trampoline.** Phoenix routes through its LSP and needs no gossip. Whether
  LDK's trampoline support would let the wallet skip RGS is unchecked.
- **Mainnet.** It is not one of the wallet's networks (Boundaries &
  constraints). What must hold first includes a copy of the channel state
  (spec 02, Open questions). Settled by adding it to the networks once that
  holds.
