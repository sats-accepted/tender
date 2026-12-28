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
regtest included, and the SDK is pre-release and not on crates.io
(Evidence).

**Rejected: bLIP-36 on-the-fly funding, Phoenix's own mechanism.** It splices
liquidity into the one channel when a payment arrives, priced by liquidity
ads. LDK does not implement liquidity ads, and keeps dual funding behind a
build flag (Evidence). Building both into LDK's channel state machine, for a
bLIP and a BOLT change that are still open pull requests, is out of
proportion to what the wallet needs.

**Rejected: a protocol of our own.** New liquidity messages that only this
wallet and this LSP speak would have no other implementation to test against
and no spec to hold the LSP to, and it would be tempting to drop the fee quote
along the way. The splice branch below adds no message: it is the splice
option proposed for bLIP-52 (Evidence).

**Rejected: channels whose commitment pays a fee.** On non-anchor and anchor
channels the LSP proposes a commitment feerate and the wallet closes the
channel when it judges that feerate too low. A wallet and an LSP reading
different fee sources can disagree in a fee spike, and the user loses the
channel for it (Evidence). Non-anchor channels would let the wallet close
alone without coins of its own, but only at the feerate last agreed, and LDK
does not support the legacy anchors Phoenix started on. Zero-fee commitments
remove the feerate from the channel. LDK documents them as needing an on-chain
reserve, and the wallet relies on the LSP instead.

**Rejected: LSPS2 exactly as written, a new channel for each shortfall.**
Every new channel splits the balance, costs an on-chain open, and leaves
payments larger than any one channel to multi-part routing. The user would
see channels.

**Rejected, for now: rbitcoin as the chain source.** rbitcoin is a full node
that serves Electrum. If LDK Node still synced over Electrum, rbitcoin would
replace both Bitcoin Core and the server in front of it (Evidence). Its
release refuses a zero-fee commitment on every path. Its fixes are unreleased,
and the LSP's node gets past LDK Node's version check only by rbitcoin
reporting itself as a Core version it is not. It has its own consensus code,
which is pre-1.0. Serving only the wallets through it would add a second full
node beside the LSP's Core (Evidence). Inference: a wallet syncing through the
release would not see the LSP's force-close until it confirmed, and a second
consensus implementation would sit between the wallets and the LSP. For the
wallets, this is reopened once LDK Node syncs from something rbitcoin serves
(Electrum again, or the rbitcoin chain source tnull has started) and a release
carries its #1407, #1160 and #1159. For the LSP's node, it is reopened by
rbitcoin 1.0.

## Behavior

### One channel

- The wallet has at most one usable channel, and it is with the LSP. The
  wallet never opens a channel to anyone else, and only accepts channels from
  the LSP.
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
    channel's old room cannot be forwarded that early (Evidence).

  The wallet cannot tell the two apart on the wire until the channel or the
  splice arrives, and it checks both the same way. If the wallet disconnects
  or the splice fails before `tx_signatures` are exchanged, the LSP fails the
  payment back at once (Failure Modes).
- A receive larger than the channel is bought like any other, whatever the
  channel opened with. Each end's in-flight cap is the value of each funding,
  so the splice raises it with the channel (Constraints, Evidence). The LSP
  splices only if the wallet's advertised cap carries the payment, which it
  always does for a wallet whose cap follows splices.
- Either way the LSP forwards at least the payment less the quoted fee. The
  wallet claims it only if the fee withheld is at most the `opening_fee` it
  bought (bLIP-52 §5). Otherwise it fails the payment back to the payer. The
  receive returns that fee with the invoice, so the user sees it before any
  payer pays. Over a channel with room, the fee is zero (Evidence).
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
  and the highest the LSP allows (Failure Modes, Evidence).

### Zero confirmations, and whose trust it is

- The wallet accepts the LSP's channel at zero confirmations and locks every
  splice on it at zero confirmations. It extends this trust only to the LSP.
  On a splice the trust covers the whole channel balance, not only the amount
  the splice adds (Failure Modes).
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
  one spent twice on purpose (Failure Modes). The one exception is the
  wallet's own force-close. It may spend a coin reserved for its splice until
  that splice's transaction is broadcast, because a close does not wait for a
  splice still being negotiated (Evidence).

### What the defaults trust

The LSP never holds the user's keys, and is trusted for liveness and
liquidity. The defaults also trust it, and others, in the ways below, and
seven of them put funds at stake (Failure Modes). Until the LSP's open or
splice confirms, the LSP could double-spend the funding and take what the
channel holds. With no fee reserve, a received payment the LSP does not settle
can expire into its hands. The same can happen when the LSP operator's chain
source does not relay the wallet's close. If the wallet stays offline past
`our_to_self_delay`, the LSP could broadcast a revoked state and claim the
channel before the wallet penalizes it. On VSS under default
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
| The chain source relays the wallet's force-close and reports blocks and fees truthfully, with a received payment the LSP does not settle, the channel balance if the LSP publishes a revoked state, and the wallet's coins on chain at stake | The LSP operator's Esplora server | A Bitcoin Core and an Esplora server of the user's own | Boundaries |
| The chain source keeps the scripts, transactions and outputs the wallet watches private | The LSP operator's Esplora server | A Bitcoin Core and an Esplora server of the user's own | Boundaries |

Which of these become settings, and on which surfaces, is open (Open
Questions).

### Channel type: zero-fee commitments

- The channel uses zero-fee commitments: the commitment transaction pays no
  fee and carries a keyless pay-to-anchor output. Whoever holds the commitment
  and has coins can get it confirmed by spending that output in a child
  transaction. Neither side ever proposes a commitment feerate, so the two
  cannot disagree on one.
- The wallet holds on-chain coins only until they splice into the channel
  (spec 03), and does not keep any as a fee reserve. Without them, it relies
  on the LSP to get a force-close confirmed, the same trust Phoenix users
  place in their LSP.
- When the wallet closes the channel itself, any confirmed coins it has pay
  for the child, and it broadcasts the commitment and the child together. With
  too few, it broadcasts neither, so nobody else can see the commitment and
  pay for it. It keeps trying while it runs, across restarts too, so a deposit
  made later gets the close out once it has confirmed, the wallet has synced
  it, and it covers LDK's target rate as it has risen by then (Evidence).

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
  a receive, the routing fee on a send, and the on-chain fee rate of a splice
  or an on-chain send. A fee over its limit is refused, never paid silently.
  The refusal names the limit, and also the quote if there is one. An on-chain
  send may name its own fee rate instead (spec 03, Fee rate).
- The fees of the wallet's own force-close and of its claims on that close's
  payments are the exception. They are bounded only by the coins the wallet
  has on chain and by LDK's target rate. The target starts at the fee
  estimate, rises while the close is unconfirmed until it is 5 times the
  estimate, and never falls when the estimate does (Evidence, Open Questions).
- Each limit has a default in the library, and the user can override it. No
  limit has to be set. A default lets ordinary payments through and refuses a
  quote far above what the market charges. Each value below names its source,
  and a limit that another spec owns gives its default there. The defaults for
  the on-chain fee rate and the splice-in fee share are in spec 03.
- The routing-fee limit defaults to 1% of the amount plus 50 sat, the limit
  LDK applies to a send that names none (Evidence).
- The wallet chooses among the LSP's quotes itself: the cheapest
  `opening_fee` for the amount (bLIP-52, "Computing The `opening_fee`")
  among the quotes that allow the wallet's `our_to_self_delay`, serve the
  amount and outlast the invoice. It buys
  that quote only if the fee is within the liquidity-fee limit and less
  than the amount, which bLIP-52 has the LSP require (Evidence). While the
  LSP does not answer, or refuses the buy, the wallet starts over with
  fresh quotes, three times in all, and checks each choice again.
- The liquidity-fee limit is a share of the amount, 2% by default, and an
  optional maximum total, unset by default. Both hold when both are set, so
  a total only tightens the share. They are set in the wallet's
  configuration rather than with each receive.
- The 2% is the maintainer's choice of a general bound, not any LSP's price. A
  share fits a tip and a large receive at once, which a total cannot. It has
  no absolute ceiling, so a 10,000,000 sat receive may pay 200,000 sat. It
  suits an LSP that charges a rate, and refuses small receives from one with a
  minimum fee: the 10,000 sat minimum in LDK Server's sample config (Evidence)
  is over 2% of any receive below 500,000 sat. A user of such an LSP raises
  the share.
- A receive that may need inbound capacity has an amount. The wallet does not
  issue an amountless LSPS2 invoice, since without an amount a quote has no
  fee to check before the invoice exists.

### Routing

- The wallet takes its view of the network from a Rapid Gossip Sync snapshot
  and computes routes itself, so a cold start can pay once the snapshot is
  applied.
- Each snapshot download has LDK Node's 5 s unless the library's settings
  give it longer: a full snapshot over a slow link takes longer than that
  (Evidence).
- A new network graph reserves LDK's default room unless the library's
  settings name the nodes and channels to reserve: on mainnet the default is
  room for the whole public network, which a device with little memory cannot
  spare. On other networks the default reserves no room (Evidence). A graph
  read back from the node's store is sized from its contents.
- A send made before any snapshot is applied, by a wallet with a channel,
  first syncs one, or takes the outcome of a sync already in flight, while it
  waits for the channel with the LSP. So it waits up to the download timeout
  while the server cannot be reached: without a snapshot the send has no graph
  to route on. A snapshot without an update does not count as applied
  (Evidence), so on such a network every send syncs first.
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

## Boundaries

The wallet owns its keys, its channel state, its payment decisions and the
user's fee limits.

The LSP owns its liquidity and how it prices it. The wallet relies on the LSP
to:

- be a public node of its own, with announced channels, so that payers can
  route to the wallet through it;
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
branch (Evidence). The splice branch is tracked upstream. Until it lands, the
LSP carries the patch, and the patch is offered upstream. Both ends pin LDK
Node main past ldk-node#1037 (`a99d50c`), which reserves the coins behind an
open or a splice, and the LSP's LDK Server carries a commit that builds it
against that revision until upstream LDK Server moves to it (Evidence). Until
those patches are upstream, only an LSP on the forks' revisions does all of
the above. The splice option is an open bLIP-52 revision, and several of the
behaviours rely on patches the forks carry (Open Questions, Leaving the
forks). An LSP on another implementation needs the same behaviours, and those
on the wire need a BOLT or bLIP rule before it can be relied on for them
(Beyond the BOLTs and bLIPs, below).

The LSP's operator runs the chain source: Bitcoin Core v29 or later, unpruned,
which the LSP's node uses over RPC, with Blockstream's electrs in front of it
serving the wallets Esplora's REST API (Evidence). The wallets do not sync
from that Bitcoin Core. LDK Node's bitcoind chain source takes RPC
credentials, which Bitcoin Core treats as significant control over the node
and the files it can reach. Bitcoin Core also says that its command whitelists
are not a robust boundary between users. And its RPC is not built for the
public Internet (Evidence). The wallets use Esplora because LDK Node dropped
Electrum, and over Esplora LDK's Lightning sync asks by transaction and
outpoint, so no third party can grow what that sync downloads. The risk is
that LDK drops this REST API too (Evidence). The wallet broadcasts a zero-fee
commitment and its child as a package, which the server passes to the node's
`submitpackage`. LDK Node refuses to start with zero-fee commitments against a
server that does not take a package. The chain source sees every script,
transaction and output the wallets watch. It is trusted for privacy as the LSP
is for liquidity. The wallet also depends on an RGS server, which its
configuration names as it names the Esplora server. The library has no default
for either, although LDK Node would sync, if no server were named, from
`https://blockstream.info/api` (Evidence). A mobile surface adds a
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
(Evidence). It takes each transaction raw instead, at most 4,000,000 bytes by
consensus, and reads the history pages and single-transaction summaries only
for txids, status and prevouts, streamed. Because those payer-inflatable
bodies bypass `max_response_size` under `EsploraTxSource::Raw` and are bounded
by the history budgets instead, `EsploraLimits::with_max_response_bytes`
(unset by default, mapping to `EsploraResponseLimits::max_response_size`) lets
a host with limited memory bound the remaining fixed-shape GET JSON, text and
hex responses in both Esplora clients (Evidence). The wallet caps a raw body
at 4 MiB. It does not follow redirects, which could lead to another host. It
keeps 512 bytes of an error body, which reaches its logs. It keeps at most 4
MiB of one transaction's prevouts and 16 MiB of a page's. No standard
transaction's prevouts take more than about 0.55 MB, so only a miner can trip
the first, which fails the sync. Past the second, a transaction keeps its txid
and status but not its prevouts, so its fee is unknown, and the sync goes on:
16 MiB keeps the prevouts of about 40 of the largest standard transactions, of
the up to 75 a page lists, and the four pages read at once hold at most 64 MiB
(Evidence). Those three limits (the parallel request count and the
per-transaction and per-page prevout budgets) are the library's defaults. Its
settings let an embedder with less memory tighten them within safety floors.
These are 1 to 64 parallel requests (LDK Node's clamp bounds), at least 640
KiB (655,360 B) per transaction so no standard transaction can trip the sync
failure, and a page budget at least as large as the per-transaction one, plus
an optional `EsploraLimits::with_max_response_bytes` cap of at least 64 KiB
(65,536 B), well above `GET /blocks`' 4-6 KiB summary page so a misconfigured
cap cannot pass start and fail every on-chain sync (Evidence).

The wallet runs on the network its configuration names, regtest or a signet
(spec 01, The data dir). Any signet works. Every signet has one genesis block
(BIP 325), so LDK's chain hash, which is the genesis block's, is the same on
all of them, and LDK's checks of a peer's `init` and of an RGS snapshot cannot
tell one signet's from another's (Evidence). Every signet's invoices share one
BOLT11 prefix too. Which signet the wallet is on, Mutinynet among them, is the
one its chain source, RGS server and LSP serve. Nothing in the wallet or LDK
tells one signet from another, so keeping the three on one signet is left to
whoever configures them (inference from the checks above).

### Beyond the BOLTs and bLIPs

What the wallet and the LSP do on the wire that no merged BOLT or bLIP
specifies, or that one forbids. Merged bLIP-52 has no splice, so the splice
rows are measured against lightning/blips#65, the open revision that adds it.
Each row needs a BOLT or bLIP rule before an LSP on another implementation can
be relied on to do the same. Behaviour that stays inside one end (coin
reservation, the depth each end waits for) needs none. Where each rule belongs
is inferred from the standard's text, not proposed by it. The last column was
checked on the date in Evidence.

| What the ends do | What the standard says | Where it belongs | Proposal |
|---|---|---|---|
| The LSP splices a buy into the client's existing channel (Liquidity) | bLIP-52 opens a new channel for every buy | bLIP-52 | lightning/blips#65, open |
| The LSP forwards a splice buy only after `splice_locked` both ways (Liquidity) | blips#65: the LSP "MUST NOT require the `splice_locked` message before forwarding". BOLT 2 bounds an HTLC by every pending funding | blips#65 | None found |
| Each end's in-flight cap follows each funding: at 100% an end advertises `u64::MAX` and enforces each funding's value, and the LSP splices only if the client's cap carries the payment (Liquidity, Constraints) | BOLT 2 sets `max_htlc_value_in_flight_msat` only when the channel opens, and sets no upper bound on it | blips#65, for the LSP's check and for the LSP advertising a cap that does not limit the client below each funding (`u64::MAX` at 100%). Also a BOLT 2 TLV on `splice_init` and `splice_ack` only for a cap below 100% (Open Questions) | None found |
| A buy the LSP cannot splice is failed back, never opened as a second channel (Failure Modes) | blips#65 lets the LSP fall back to an open | blips#65 | None found |
| The LSP initiates the buy splice and the client adds nothing to it. A buy arriving while a splice of the client's own is unlocked is held until that splice locks, and failed back once its HTLC is too close to expiry, or `valid_until` passes (Failure Modes) | BOLT 2 lets the acceptor contribute in `splice_ack`, and forbids `splice_init` while another splice is unlocked. blips#65 says what the LSP does in neither case | blips#65 | None found |
| The LSP holds a buy's payment across a disconnect after `tx_signatures`, and across its own restart, until the splice locks (Failure Modes) | blips#65 covers a disconnect only before `tx_signatures` | blips#65 | None found |
| A buy splice locks at zero confirmations, which the client trusts the LSP for (What the defaults trust) | blips#65 leaves bLIP-52's Trust Models, written for a funding transaction, unchanged | blips#65 | None found |
| A channel opened at zero confirmations without the `option_zeroconf` channel type, whose splices lock at a depth chosen per splice and can be fee-bumped until they lock (spec 03) | BOLT 2 ties both `tx_init_rbf` and sending `splice_locked` at once to "`option_zeroconf` has been negotiated", and does not say whether the init bit or the channel type counts | BOLT 2: what "negotiated" means, or a per-splice rule for `tx_init_rbf` and `splice_locked` | None found |
| The LSP holds no reserve against the client (One balance) | BOLT 2: the receiver of `open_channel` "MUST fail the channel" if `dust_limit_satoshis` is greater than `channel_reserve_satoshis` | BOLT 2 and BOLT 9, `option_zero_reserve` | lightning/bolts#1140, open |

## Failure Modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| LSP offline, no payments pending | Cannot send or receive. The balance is still shown | The wallet's. Nothing is at risk while it waits, and nothing closes the channel |
| LSP goes silent after the wallet revealed the preimage of a payment it received | The payment shows as received but the channel stops updating | At risk: the LSP can wait for the payment's expiry and claim it on chain. To claim it first the wallet has to be running, with confirmed coins it has synced that cover both its commitment and its claim at LDK's target rate (Open Questions) |
| The wallet closes the channel with too few confirmed coins for the child at LDK's target rate | The close waits, though the coins might pay a lower rate. A large enough deposit gets it out once it confirms | The wallet's, but for a payment it has claimed that expires first, as in the row above |
| The wallet closes the channel while fees are high, or its close stays unconfirmed for many blocks | The close and its claims confirm at LDK's target rate, up to 5 times the estimate and over the on-chain fee-rate limit | The wallet's, less a fee that can take every coin it has on chain. The channel's balance does not pay any of it |
| The LSP goes silent and so does the chain source its operator runs: it drops the wallet's close, hides new blocks or inflates the fee estimates | The close stays unconfirmed however many coins the wallet has, or pays far more than it needs to | The wallet's, but for a payment it has claimed that expires first, which the LSP can then claim. A chain source of the user's own avoids it (What the defaults trust) |
| The wallet starts on a stale store (a rolled-back server or a restored backup, spec 06) that holds a sent payment at least 3 blocks past its expiry, or a received one it has claimed that expires within 36 blocks or has expired | The wallet closes the channel on a revoked commitment, and broadcasts it at once if it has confirmed coins. With none, the close is saved, across restarts, and goes out if a deposit confirms while the channel's funding is still unspent. An honest LSP the wallet reaches closes on its latest state, and once that confirms a deposit sends nothing, so with no coins at the start the loss takes an LSP that is unreachable, holds its close back or cannot get it confirmed (Evidence) | The LSP can claim the whole channel balance once the revoked commitment confirms. If the LSP's close confirms instead, the wallet is paid its balance |
| The wallet starts on a stale store, such as when it restarts after halting on the LSP's proof that it is stale (spec 06), after the LSP has closed the channel and before the wallet has seen that close confirm | The LSP no longer knows the channel and answers the wallet's `channel_reestablish` with an invalid one, on which the wallet closes on its own revoked commitment, sent or saved as in the row above. No payment need be near its expiry. A host never starts from an old copy, and after such a halt does not start a wallet with coins on chain until the LSP's close has confirmed (spec 06, Evidence) | The LSP can claim the whole channel balance once the revoked commitment confirms. If the LSP's close confirms instead, the wallet is paid its balance |
| LSP quotes over the liquidity-fee limit | The receive is refused before an invoice exists, with the cheapest quote's fee for the amount, the limit, and the payment sizes the LSP serves | Nothing moved |
| The amount is outside every quote's payment-size range | The receive is refused before an invoice exists, with the payment sizes the LSP serves. No quote has a fee for the amount | Nothing moved |
| The invoice would outlast every quote that serves the amount | The receive is refused before an invoice exists, with the longest expiry those quotes allow | Nothing moved |
| The LSP answers with no quote, which bLIP-52 allows it, or only ones that expire too soon to back an invoice | The receive is refused before an invoice exists, as one to ask again later | Nothing moved |
| Every quote's `max_client_to_self_delay` is below the wallet's `our_to_self_delay` | The receive is refused before an invoice exists, naming the wallet's delay and the highest `max_client_to_self_delay` the LSP allows | Nothing moved |
| The LSP lacks the coins for a buy its quote allowed | The invoice exists, and the LSP fails the payment back when it arrives, before forwarding anything. The wallet sees only an invoice that stays unpaid. The LSP quotes a fixed payment-size range and checks its coins only then. The payer sees `unknown_next_peer`, so it may give up, as for a rejected open (Evidence, Open Questions) | The payer keeps it |
| No route to the payee within the routing-fee limit | The send is refused with the limit and the node's "no route". LDK does not say which limit stopped the route (Evidence). On a cold start with no snapshot, see RGS snapshot unavailable | Nothing moved |
| The channel to the LSP is not reestablished after the node starts (a daemon start, a mobile wake) | A send or receive waits briefly for it, then is refused. A receive never buys a second channel for it | Nothing moved |
| LSP withholds more than it quoted | The payment is failed back, and the wallet raises an event naming the fee withheld and the fee quoted. The invoice stays open for a retry (spec 01) | The payer keeps it. The LSP's splice or channel, if made, holds only the LSP's funds |
| The wallet disconnects or rejects the open before it is signed, or the splice fails before `tx_signatures` | The LSP fails the payment back at once. bLIP-52 §5 for an open and lightning/blips#65 for a splice ask for `temporary_channel_failure`, so the payer can retry. LDK fails an intercepted payment with `unknown_next_peer`, a permanent failure, so a payer may give up instead (Evidence, Open Questions) | The payer keeps it |
| A receive larger than the wallet's in-flight cap, on a channel opened before both ends ran the patch that lets the cap follow splices, whose cap stays at the opening value (Constraints) | The invoice is made and stays unpaid until it expires: the LSP fails the payment back before it splices, as `existing_client_buys = "splice_or_fail"` says, so nothing reaches the wallet. The LSP never buys a second channel for it, nor a splice that could not carry it | The payer keeps it |
| A force-close while the channel's open or latest splice is unconfirmed | No commitment confirms until that transaction does: the commitment is a TRUC (v3) transaction, the open or splice is not, and BIP 431 does not allow relaying a TRUC transaction with an unconfirmed non-TRUC ancestor (inference from BIP 431 rule 2 and the v2 open and splice, not tried on the harness) | Unchanged, but locked in the channel until the open or splice confirms. If it never does, see the double-spend rows |
| A splice or open fails before `tx_signatures` are signed (including client disconnect during negotiation) | The LSP cancels the unnegotiated splice and fails the incoming payment back with `temporary_channel_failure` (`unknown_next_peer` once `valid_until` passes) | The payer keeps it and can retry |
| Client disconnects after `tx_signatures` are signed, before `splice_locked` completes (Stage 3b 1-RTT hold) | The splice is already signed and broadcast. On reconnect the splice locks. The LSP holds the intercepted forward in persisted `pending_reestablish_forwards` until `channel_reestablish` and forwards it once `ChannelReady` (`splice_locked`) fires | Unchanged. If the client stays offline past the HTLC's CLTV expiry, LDK sweeps and fails the payment back to the payer |
| Client stays offline while an unconfirmed splice or pending reestablish holds an intercepted payment | LDK's CLTV expiry sweep fails the held HTLC back to the payer once its expiry is reached. The broadcast splice remains on-chain | The payer keeps the payment. The LSP retains its spliced capacity on the channel |
| The wallet and the LSP start a splice at once (quiescence tie) | BOLT 2 makes the funder, the LSP, the quiescence initiator, so the LSP's splice goes first. Neither side's queued contribution joins the other's splice or aborts it. The wallet initiates its own once the LSP's ends. A buy that arrives while the wallet's splice is unlocked is held by the LSP until that splice locks. The HTLC's own expiry ends that wait long before `valid_until` does: the wallet refuses the payment one block after it was sent, plus a block for each block of expiry the payer added (spec 03, Evidence). That is why the wallet refuses such receives first (spec 03) | Unaffected |
| Third party spams dust to one of the wallet's on-chain addresses | The on-chain wallet's sync asks by script and pages through that address's whole history, 25 transactions a request, from the first page on every sync. Once that takes longer than LDK Node's 60 s on-chain sync timeout, every on-chain sync fails (inference). The Lightning sync asks by transaction and outpoint and is unaffected (Evidence) | Unaffected. The on-chain view and `synced_at` stop advancing while on-chain syncs fail |
| LSP double-spends a zero-confirmation open | The new channel and the payment received through it disappear | The LSP. This is the trust the wallet places in it, and the reason it is placed in the LSP only |
| LSP double-spends its input to a zero-confirmation splice, on purpose or because it reused a coin it had not reserved | The splice never confirms. The old funding output is still unspent, but the wallet's commitments on it were revoked by the updates made after the splice locked, so the channel can only be closed by the LSP or on a revoked state | The LSP can take the whole channel balance, not only what the splice added (inference from how splicing reuses commitment numbers, not traced in LDK's code) |
| The wallet broadcasts a revoked state | Nothing. Only a buggy or malicious wallet does this, or one on a stale store (above) | The LSP claims the state's outputs with the revocation key. With no reserve the wallet's side of that state may be empty, so the wallet risks nothing by trying. This is the risk the LSP accepts for its clients. On a stale store that side can be the whole channel balance (above) |
| RGS snapshot unavailable | Sends route on the last snapshot applied. On a cold start a send routes on the invoice's route hints alone, and one they do not reach is refused, naming the RGS server and why the sync failed (Routing) | Unaffected |
| Wallet state lost, seed kept | See Open Questions | See Open Questions |

## Constraints

- Lightning from LDK Node, pinned to a revision of its main branch on both the
  wallet and the LSP, on LDK 0.3-rc5: zero-fee commitments, splice records and
  per-contribution splice depths are in no release of LDK Node. Both run the
  same revision, apart from wallet-only patches that change nothing said to a
  peer, and LDK Server is built against it: splicing moved feature bits
  between LDK 0.2 and 0.3 (Optech Newsletter #392), and two ends on different
  revisions can fail to splice. While one end has moved and the other has not,
  both must still resolve the same LDK revision (apart from wallet-only
  patches that change no feature bits, wire messages or persisted formats),
  and LDK Node must set the feature bits the same way (Evidence). Where the
  wallet needs LDK Node to do more, it pins that revision plus its own
  patches, carried in a fork and offered upstream, which change what LDK Node
  tells the wallet and do not change anything it says to a peer. The
  exceptions are the rust-lightning patches that change what each end says to
  the other, and both ends run them: the two spec 03 names, RBF eligibility
  decided per splice and contributions only in splices their owner initiates,
  and the in-flight cap that follows splices. In that one, an end whose cap is
  100% of the channel, LDK's default for an unannounced channel, which LDK
  Node keeps, advertises `u64::MAX` and enforces each funding's value instead,
  and each end caps its peer's advertised value at each funding's value where
  it uses it (Evidence). Every pre-release dependency is pinned to the commit
  its Evidence was read at.
- Each fee limit has one default, defined in the library, and every
  surface lets the user override it.
- Zero-confirmation trust is per peer and granted to the LSP alone.
- Amounts are integers: millisatoshis or satoshis, the unit in the type.

## Evidence

Read on 2026-11-15, except the entries on coin reservation, Phoenix's
channel types, the zero-fee commitment proposal for mobile wallets, LDK's
anchor types, its feerate checks, LDK Node's zero-fee commitment option,
lightning/blips#65, LDK 0.3's splice depths, ldk-node#1231, bLIP-55,
ldk-node#993, bdk_wallet#259, ldk-node#1037, Optech #392, LDK
Node's LSPS2 client, bLIP-52's fee formula, LDK Server's pin, LDK 0.3-rc3's
splice depth, LDK Node's chain source checks, read on
2026-11-16, and the entries on LDK Node's inbound channel type, its
SQLite store, its fail-back of an overcharged payment, its send, its
zero-reserve LSPS2 channels, its store-before-event ordering, the
wallet's LDK Node fork and the chrono advisory, read on 2026-11-17. Entries
read on 2026-11-22 or later say so.

- bLIP-52 (LSPS2), "Flow (LSP Trusts Client Model)": "The LSP recognizes the
  next hop SCID as being a JIT channel request, and opens a 0-confirmation
  channel to the client". bkb `bkb_lookup_blip 52`.
- bLIP-52 §5, "Channel Opening And Forwarding": "The client MUST check that
  the sum of all `extra_fee`s in a single multipart payment ... is less than
  or equal to the `opening_fee`". §5 only describes a channel open. A splice
  is not part of the bLIP. bkb `bkb_lookup_blip 52`.
- bLIP-52 §5, "Channel Opening And Forwarding": "The LSP MUST ensure that all
  parts forwarded sum up to at least `payment_size_msat - opening_fee`." Read
  2026-12-21, bkb `bkb_lookup_blip 52`.
- bLIP-52 §6, "Post-opening Normal Operation": "the client MUST use the
  `alias` for future invoices on the channel". bkb `bkb_lookup_blip 52`.
- Phoenix keeps "a single dynamic channel that is rebalanced using splicing".
  Optech Newsletter #260 (2023-07-19).
- Eclair's on-the-fly funding: "When using on-the-fly funding, we use a single
  channel with our peer. If they try to open another channel while one is
  available, we reject their request and expect a splice instead."
  ACINQ/eclair#2861, merged 2024-09-25.
- bLIP-36 (on-the-fly funding) "uses dual-funding, splicing and liquidity
  ads" and recommends 0-conf; lightning/blips#36, open. Liquidity ads are
  lightning/bolts#1153, open.
- LDK 0.2.8 has no liquidity ads or on-the-fly funding: `lightning/` does not
  have `will_fund`, `request_funding` or `will_add_htlc`.
  `lightning-liquidity` implements LSPS0, LSPS1, LSPS2 and LSPS5. Read in a
  checkout of tag `v0.2.8`. LDK has discussed liquidity ads without
  implementing them: rust-lightning#4046 review (2025-09-15), "We have been
  discussing liquidity ads lately".
- Dual funding is in BOLT 2 (lightning/bolts#851, closed, and LDK's
  `open_channel2` doc links the master copy of `02-peer-protocol.md`). LDK
  0.2.8 gates it behind `#[cfg(dual_funding)]`
  (`lightning/src/ln/channelmanager.rs:15936`), and the splice acceptor cannot
  contribute funds: `// TODO(splicing): Currently not possible to contribute
  on the splicing-acceptor side` (`channelmanager.rs`,
  `internal_splice_init`).
- LDK 0.2.8 splice depth, `lightning/src/ln/channel.rs:2607-2620`, from commit
  `9556ac046` "Require the configured minimum depth for splices" (contained in
  tag `v0.2.8`): a splice inherits zero confirmations only on a channel
  accepted from a trusted peer at zero confirmations. Otherwise it needs
  `max(minimum_depth, 1)`. So the wallet locks the LSP's splices at once, and
  the LSP, which opened the channel, waits at least one block even for a
  splice only it funded. LDK 0.3 replaces this rule with per-contribution
  depths (below). Tag `v0.2.7` does not contain `9556ac046`. Before that
  commit, the opener's splices inherited the channel's `minimum_depth`, which
  is 0 when the wallet accepted the channel at zero confirmations, so an LSP
  on 0.2.7 locks every splice at once, the wallet's own coins included.
- LDK Node 0.7.1 (crates.io, `rust-version = "1.85"`, and its published
  `Cargo.lock` resolves `lightning` to 0.2.7) has `set_liquidity_source_lsps2`
  and `set_gossip_source_rgs` (`src/builder.rs:463, 421`), `splice_in` and
  `splice_out` (`src/lib.rs:1260, 1375`), and `trusted_peers_no_reserve`
  (`src/config.rs:243`). For channels from its LSPS2 LSP it sets
  `accept_underpaying_htlcs` (`src/event.rs:1248-1264`), and it fails back a
  payment whose `counterparty_skimmed_fee_msat` exceeds the fee limit
  (`src/event.rs:704-712`). Inference: neither check depends on whether the
  capacity came from an open or a splice.
- LDK Node `179b4b2` (2026-10-07, the revision LDK Server `d7e7a2e` pins) does
  not show its caller the LSPS2 quote. `receive_via_jit_channel` takes the
  amount and one `max_total_lsp_fee_limit_msat`
  (`src/payment/bolt11.rs:636-639`). Inside it LDK Node fetches the menu,
  skips quotes whose payment-size range excludes the amount or whose
  `opening_fee` overflows, and picks the cheapest. It refuses with
  `Error::LiquidityFeeTooHigh`, a variant with no fields, if that fee exceeds
  the limit, and with `Error::LiquidityRequestFailed` if no quote is left. The
  quote and the range reach only a log line
  (`src/liquidity/client/lsps2.rs:59-104`). The public `Liquidity` handle
  exposes LSPS1 alone (`src/liquidity/mod.rs:209`). LDK Node records the
  chosen quote's fee in the invoice's payment metadata and checks the skimmed
  fee against it on arrival (`src/event.rs:920-952`). The amountless
  `receive_variable_amount_via_jit_channel` takes only a ppm limit, picks the
  quote with the lowest `proportional` and ignores `min_fee_msat`
  (`lsps2.rs:139-172`). Line numbers are `179b4b2`'s. At `ef03aee` the
  amountless path ranks quotes by `proportional`, checks only `min_fee_msat`
  against the configured total before the invoice exists
  (`variable_lease_fees`, `src/liquidity/client/lsps2/state.rs:514-530`), and
  records the total in the invoice for the check on arrival
  (`src/liquidity/client/lsps2/mod.rs:375-379`).
- The fork's LDK Node `21aee69` shows the caller the quotes and buys the
  one it chooses: `Bolt11Payment::lsps2_offers` and
  `receive_via_jit_channel_with_offer` (`src/payment/bolt11.rs:697, 721`),
  neither of which retries. The buy refuses a fee over the node's
  configured total or the amount (`max_fixed_amount_fee_msat`,
  `src/liquidity/client/lsps2/mod.rs:1137`), and records the quote's fee in
  the invoice as the only limit a fixed-amount payment is held to when it
  arrives (`mod.rs:430-463`, `src/event.rs:1004-1029, 1445-1503`).
  `LSPS2Offer::max_invoice_expiry_secs` (`mod.rs:174`) gives the longest
  invoice a quote backs. Read 2026-12-08.
- LDK Server's sample config sells liquidity at `channel_opening_fee_ppm =
  1000` with `min_channel_opening_fee_msat = 10000000`, 10,000 sat
  (`contrib/ldk-server-config.toml:122, 128` at `ba5c446`, read
  2026-12-08).
- The LSP's staging node (mutinynet) still runs LDK Server `ba5c446`, the rev
  this repo pinned before `3c4a656`, and has sold liquidity on one schedule
  since 2026-12-12. Its `lsps2.get_info` on 2026-12-16 returned one menu
  entry: `min_fee_msat` "0", `proportional` 10000, `min_lifetime` 4320,
  `max_client_to_self_delay` 1440, `min_payment_size_msat` "1010102" and
  `max_payment_size_msat` "250000000", with `valid_until` 48 hours after the
  response. A client checked the payment-size bounds on 2026-12-13: the
  minimum and maximum bought, and one msat outside either was refused.
  `get_info` carries no over-provisioning. JIT opens observed on 2026-12-13
  show 1,000,000 ppm. A 1,010,102 msat payment paid a 10,102 msat fee and
  opened a 2,000 sat channel at zero confirmations, forwarding 1,000,000 msat.
  Three 5,000,000 msat payments from an LND payer each paid 50,000 msat and
  opened 9,900 sat, forwarding 4,950,000 msat. Both are the forwarded amount
  plus 1,000,000 ppm of it, LDK Node's over-provisioning step
  (`src/liquidity/service/lsps2.rs:1693-1697` at `8902f23`, the same at
  `681da29:1665-1669`, which `ba5c446` pins). The harness LSP takes this
  schedule.
- bLIP-52's `lsps2.get_info` takes only a `token`, so a menu is not for an
  amount, and "The LSP MAY return an empty array" ("1. API Information").
  On a buy that names its `payment_size_msat`, the LSP "MUST check that the
  resulting `opening_fee` is strictly less than the `payment_size_msat`"
  ("2. Request JIT Channel"), as lightning-liquidity does
  (`lightning-liquidity/src/lsps2/service.rs:3334` at `d94367cbb`). bkb
  `bkb_lookup_blip 52`, read 2026-12-08.
- LDK Node main moved the LSPS2 fee limit from each receive call to the node's
  configuration: "Move LSPS2 fee policy out of individual BOLT11 receive calls
  and into node configuration" (`1299d90`, in ldk-node#999, merged as
  `d6f9564` on 2026-11-17). At main `0fc5565`,
  `Config::lsps2_max_total_lsp_fee_limit_msat` (`src/config.rs:328-335`) is
  the only limit, and a fixed-amount fee is also capped at the amount
  (`max_fixed_amount_fee_msat`,
  `src/liquidity/client/lsps2/mod.rs:1027-1030`). #999 builds BOLT12 invoices
  in the background, where no call could carry a limit. jkczyz's review of
  2026-10-21 noted the lost per-invoice control, and on 2026-10-27 proposed a
  node-wide proportional cap beside the total, with an optional per-call
  override for BOLT11. tnull (2026-10-29) left finer control to "an eventual
  follow-up". Read 2026-11-23.
- Read 2026-12-21, at LDK Node `1567da0` on rust-lightning `9eddac4ff`.
  `receive_via_jit_channel_with_offer` buys the offer it is given
  (`buy_offer`, `src/liquidity/client/lsps2/mod.rs:500-530`), whose fee is
  `state::opening_fees` (`src/liquidity/client/lsps2/state.rs:515-529`):
  lightning-liquidity's `compute_opening_fee(amount_msat,
  params.min_fee_msat, params.proportional as u64)`, which is
  `payment_size_msat.checked_mul(opening_fee_proportional).map(|f|
  f.div_ceil(1_000_000)).map(|f| core::cmp::max(f, opening_fee_min_fee_msat))`
  (`lightning-liquidity/src/lsps2/utils.rs:58-65`). It stores that fee as the
  invoice's `max_total_opening_fee_msat` (`mod.rs:457-461`) and returns only
  the invoice. A payment from which the LSP withheld more is failed back as
  `ExcessiveSkimmedFee`. On an invoice with no LSPS2 metadata, which
  `receive_inner` makes for the channel route (`src/payment/bolt11.rs:94-112`),
  any fee withheld is failed back as `UnexpectedSkimmedFee`
  (`src/event.rs:1851-1905`). Inference: the fee the wallet's own choice of
  quote computes, the one checked against the limit, is the most the LSP may
  withhold, and zero over a channel.
- bLIP-52, "Computing The `opening_fee`", prints the division as
  `/ 10000000`, ten million, and the rounding constant as `999999` in the
  formula and `9999999` in the bullet after it. Its two reference routines in
  that section use `+ 999999` and `/ 1000000`, and "1. API Information"
  defines `proportional` as millisatoshis "for every 1 million millisatoshis
  of payment size". The wallet follows the routines. bkb `bkb_lookup_blip
  52`.
- LDK Node 0.7 records a splice-in as "a generic outbound send, fee often 0
  with the fee folded into the amount" and a splice-out to an external address
  as "no record at all". The comment reports a classified
  `InteractiveFunding` record as already on main and slated for 0.8, which is
  unreleased. ldk-node#930, comment of 2026-08-20.
- LDK Node 0.7.1 does not reserve the coins it selects for a splice:
  `Node::splice_in` calls `Wallet::select_confirmed_utxos`
  (`src/lib.rs:1300-1303`), which builds a BDK transaction, returns its inputs
  and records nothing (`src/wallet/mod.rs:578-628`). BDK 2.4.0, which it
  resolves to, does not have an outpoint lock. `Wallet::cancel_tx` only "frees
  up the change address" (`bdk_wallet` `src/wallet/mod.rs:2087-2091`).
  Inference: a coin is spendable by any other transaction until the splice is
  broadcast and applied to the wallet.
- BDK added outpoint locks in bdk_wallet#259 (merged 2026-01-09 and released
  in 3.0.0): `lock_outpoint`, `unlock_outpoint`, `list_locked_outpoints`,
  `list_locked_unspent` and `is_outpoint_locked`, persisted in the wallet's
  `ChangeSet`. "When a UTXO is locked, it won't be selected for a
  transaction."
- Read 2026-11-16, superseded by the next entry: LDK Node main (`c9ead4e`,
  2026-11-12) depends on `bdk_wallet` 3.2.0 but does not call any outpoint
  lock (`src/` has no `lock_outpoint`). ldk-node#1037 (tnull, open, updated
  2026-11-13), "Fix wallet UTXO reuse for funding transactions and onchain
  spends", uses the locks "to close this gap for funding transactions and
  onchain spends" and covers splices in its third commit. jkczyz's review of
  2026-11-11: locks are persisted at coin selection and released through LDK's
  `DiscardFunding` when a splice is dropped, and "What remains is a crash
  window": a crash between persisting the locks and LDK's next manager write
  leaves the outpoints locked until something spends them, with a startup
  unlock proposed as the fix.
- ldk-node#1037 merged as `a99d50c` (2026-11-17), read at main `0fc5565` on
  2026-11-22. It locks channel funding inputs until they confirm (`4f31ca9`)
  and splice inputs during negotiation (`32196eb`), applies the wallet's
  sends to it before broadcast (`381ee4c`), selects splice inputs from
  confirmed coins only (`exclude_unconfirmed`, `src/wallet/mod.rs:2744`), and
  at startup unlocks what no channel refers to
  (`unlock_unreferenced_outpoints`, `wallet/mod.rs:676-700`, called at
  `src/lib.rs:391-415`). Inference from the code's own docs: the startup
  unlock closes the crash window jkczyz raised.
- Phoenix has no on-chain wallet to pay fees with, and its channels are built
  around that. Eclair: "Legacy option_anchor_outputs is used for Phoenix,
  because Phoenix doesn't have an on-chain wallet to pay for fees"
  (ACINQ/eclair#2753, 2023-09-27). Those HTLC transactions carry their own
  fee. Phoenix channels have since moved by splice to a custom taproot channel
  type, `phoenix_simple_taproot_channel`, with a `phoenix_zero_reserve`
  feature bit (ACINQ/eclair#3103, 2025-08-19, and #3176, 2025-09-23). Since
  ACINQ/eclair#3186 (merged 2025-10-27) eclair holds mobile wallets'
  commitments at 1 sat/vB, relying on package relay, and notes that "mobile
  wallets that don't have an on-chain wallet to use CPFP on the commit
  transaction may not be able to get their commit tx confirmed, but that was
  already the case before that change since the LSP decides the commit
  feerate".
- A proposed fix for that gap: zero-fee commitments where the peer also signs
  HTLC transactions at a high feerate, so a mobile wallet can CPFP its own
  commitment through an HTLC. "Unresponsive peer without HTLCs" stays
  unsolved, with "funds ... not at risk". t-bast, Delving Bitcoin topic 1453,
  2025-02-18.
- LDK 0.2.8 does not support the anchor type Phoenix started on: it "knows
  about the following features, but does not support them:
  `AnchorsNonzeroFeeHtlcTx`" (`lightning-types/src/features.rs:87-88`). It
  has `negotiate_anchor_zero_fee_commitments`, documented as requiring "a
  reserve of onchain funds readily available to bump transactions"
  (`lightning/src/util/config.rs:195-232`).
- LDK 0.2.8 force-closes when the peer's commitment feerate is below a floor
  from our own fee estimator, and never for one above it
  (`check_remote_fee`, `lightning/src/ln/channel.rs`). On a zero-fee
  commitment channel the only failure is a nonzero feerate: "Zero Fee
  Channels must never attempt to use a fee". LDK Node 0.7.1 sets the floor
  for non-anchor channels from the 144-block estimate and for anchor channels
  from the 1008-block estimate, less 250 sat/kWu (`src/fee_estimator.rs:94-95,
  145-151`). Inference: a wallet and an LSP reading different fee sources can
  disagree in a fee spike and close the channel, on any type but zero-fee
  commitments.
- LDK Node 0.7.1 has no zero-fee commitment option (no
  `zero_fee_commitments` in `src/`). Main has `enable_zero_fee_commitments`
  on `AnchorChannelsConfig`, and a user reports testing a force-close with
  the counterparty offline: a "feerate-0 commitment + keyless P2A fee child"
  on Mutinynet. ldk-node#987, comment of 2026-07-17.
- lightning/blips#65, "LSPS2: Support splice-in for JIT provisioning", open,
  diff read 2026-11-16 and again on 2026-11-22 at its head `d96ea05` (last
  updated 2026-07-20), unchanged. It says "the LSP MAY satisfy an LSPS2 buy by
  performing a splice-in instead of opening a new channel. This choice does
  not change any LSPS2 messages or parameters and is transparent to the
  client". It also says "the LSP SHOULD splice-in the full amount of the
  incoming payment". The LSP "MUST forward only after ... both peers have
  exchanged the `tx_signatures` message" and "MUST NOT require the
  `splice_locked` message before forwarding". It says "If the client
  disconnects or the splice negotiation fails before `tx_signatures` are
  exchanged, the LSP MUST fail the incoming payment parts with
  `temporary_channel_failure`". tnull (2026-07-20) will take it over once LDK
  has worked out "how exactly to integrate BOLT12 with bLIP-52". ldk-node#763
  (2026-01-20): "We shouldn't open a new channel with a client if we already
  have one". tnull's review of 2025-09-08: the LSP should splice "exactly the
  same liquidity to the channel as if it was opening a new channel", the new
  balance at least "`old_balance` + `payment_size_msat` - `opening_fee`", and
  the SHOULD a MUST, "1:1 the same contract as opening a new channel". On the
  MUST NOT, the review asks "Hmm why MUST NOT here?". It also raises "how the
  `min_lifetime` of the channel is changed during splice-in", unanswered in
  the text.
- LDK Server `d7e7a2e` (2026-11-12) pins LDK Node `179b4b2`
  (`ldk-server/Cargo.toml:16`), which pins `lightning` 0.3.0-rc3 at `d7a9806`,
  tag `v0.3-rc3` (LDK Node's `Cargo.toml:89`, and LDK Server's `Cargo.lock`
  agrees). LDK Node main `c9ead4e` is on the same `lightning` revision. LDK
  Server sets `enable_zero_fee_commitments` from its config
  (`ldk-server/src/main.rs:160-161`), and builds its LSPS2 service only with
  the `experimental-lsps2-support` feature (`ldk-server/Cargo.toml:40`,
  `main.rs:261-264`).
- Until 2026-12-15 the LSP's LDK Server was `ba5c446` (read 2026-12-05) on the
  maintainer's fork (`github.com/amackillop/ldk-server`, branch `wallet-0.3`):
  `16d6d36` (on `d7e7a2e`, branch `wallet-main`) plus three commits. `1b82c8a`
  builds against LDK Node `ed9f725` (`ldk-server/Cargo.toml:16`), patches
  upstream rust-lightning (including `lightning-types`) to `1040fee89`
  (`Cargo.toml:14-20`), and drops `chain-electrum` from LDK Node's default
  features behind an opt-in `chain-electrum` feature so Bitcoind and Esplora
  builds compile without `buggy_electrum_sync`, the cfg rust-lightning 0.3
  gates its Electrum sync client behind (rust-lightning `e5af5480c`, read
  2026-12-02, and `ldk-server/src/main.rs:213-228`). `86a22ab` exposes
  optional `inbound_splice_min_depth` and `outbound_splice_min_depth` under
  `[liquidity.lsps2_service]`, both defaulting to `ChannelConfig::default()`
  (6 confirmations), while leaving non-client routing channels at LDK's
  defaults (`ldk-server/src/util/config.rs:1104-1174`). `ba5c446` moves LDK
  Node to `681da29` and rust-lightning to `d94367cbb`, the in-flight cap that
  follows splices, with no change to LDK Server's code. Earlier commits on
  `wallet-main` (`da5496a` to `16d6d36`, read 2026-11-23 to 2026-11-29)
  adapted LDK Server to main's API, logged and acknowledged
  `PaymentReceiveFailed`, and exposed `splice_fallback` (`"open_channel"` or
  `"fail_payment"`). The zero-fee commitment setting and the service's feature
  gate held (`ldk-server/src/main.rs:162-163`, `ldk-server/Cargo.toml:40`,
  `main.rs:263-266`).
- Since 2026-12-15 the LSP's LDK Server is `3c4a656` (read 2026-12-16) on
  the same branch. `41ec0eb` builds it against LDK Node `7e27291` on
  rust-lightning `c541875f2` (v0.3.0-rc5 plus the fork's patches),
  `5ff7dd3` exposes
  `contribute_only_to_own_splices` (default `true`), `cd8be57` moves to LDK
  Node `175cd67` on rust-lightning `8653ce2e1`, and `c1d749a` to LDK Node
  `8902f23`. That replaces `splice_fallback` and the service's
  `outbound_splice_min_depth` with `existing_client_buys`
  (`"splice_or_open"`, `"splice_or_fail"` or `"open"`) and locks the
  service's own splices on an LSPS2 client channel at 0. `dfaf887` makes
  the key required, so a section without it fails to load rather than
  silently change what a buy does. LDK Server refuses to start on either old key,
  naming what replaces it, and on `client_trusts_lsp` with
  `"splice_or_fail"`, which would fail every buy from a client that has a
  channel (`ldk-server/src/util/config.rs:1080-1230`,
  `docs/configuration.md`). `3c4a656` drops the `[electrum]` section and
  refuses one, naming `[bitcoind]` and `[esplora]` (`config.rs:766`,
  `1146-1153`).
- LDK 0.3-rc3 has no per-contribution splice depths: they arrive in
  `f34955afe` (2026-11-10), first tagged `v0.3-rc4`. At rc3 a splice locks at
  the channel's `minimum_depth` (`lightning/src/ln/channel.rs:5101-5103`),
  overridden only for a coinbase funding outside zero-conf
  (`channel.rs:12540-12546`). The opener takes the acceptor's
  `minimum_depth` as is when `trust_own_funding_0conf` is set
  (`channel.rs:5329-5333`), which defaults to true
  (`lightning/src/util/config.rs:406`) and which LDK Node `179b4b2` does not
  change. Inference: on a channel the wallet accepted at zero confirmations,
  both ends lock every splice at 0, the wallet's own coins included.
- Re-read at `d7a9806` on 2026-11-22, the zero-conf splice lock is in the
  code, no longer an inference: the depth is
  `minimum_depth_override.or(minimum_depth)`
  (`lightning/src/ln/channel.rs:5101-5103`), the override is unset for a
  splice (`channel.rs:2949`), and a depth of 0 always counts as met
  (`check_funding_meets_minimum_depth`, `channel.rs:6979-6987`). On the
  exchange of `tx_signatures`, `channel.rs:9854-9910` exits quiescence and
  sends "0conf splice_locked" at once. BOLT 2 asks the same ("Splice
  Completion", `splice_locked` requirements, bolts `1914628`): "If
  `option_zeroconf` has been negotiated: SHOULD send `splice_locked`
  immediately after exchanging `tx_signatures`". RBF of a splice is refused
  on a channel whose depth is 0 ("has option_zeroconf, cannot RBF",
  `is_rbf_compatible`, `channel.rs:13316-13323`). At `v0.3-rc4`
  (`3c72f35a2`) the override is set to `splice_minimum_depth` on
  `tx_signatures` (`channel.rs:9926`), the maximum of the configured depths
  of the sides that contribute (`channel.rs:5130-5140`).
- LDK cannot forward a payment over a splice's new capacity before both
  `splice_locked`, at `d7a9806` (and the same at `v0.3-rc4` and main): an HTLC
  is bounded by the minimum over the current funding and every pending splice
  (`get_available_balances`, `lightning/src/ln/channel.rs:14709-14735`), as
  BOLT 2 asks ("Splice Completion": "payments must be valid for all splice
  transactions"). A splice is promoted only once `splice_locked` is both sent
  and received (`maybe_promote_splice_funding`, `channel.rs:12277-12296`), and
  only then is `Event::ChannelReady` raised for it
  (`lightning/src/events/mod.rs:1691-1698`). Inference: blips#65's "MUST NOT
  require the `splice_locked` message" cannot hold in LDK for a payment above
  the channel's old room. At zero confirmations the cost is one round trip.
- LDK fixes both ends' `max_htlc_value_in_flight_msat` when the channel opens
  and no splice path assigns either, at `d7a9806` and rust-lightning main
  `c1ad32e7c`. The acceptor's own is a percentage of the opening value
  (`lightning/src/ln/channel.rs:4522`,
  `get_holder_max_htlc_value_in_flight_msat` 7091-7108). The opener stores the
  acceptor's, clamped to the opening value (`channel.rs:5321-5324`). A sender
  caps its HTLCs by the peer's (`lightning/src/sign/tx_builder.rs:769-774`),
  and a receiver closes the channel on an HTLC past its own ("Remote HTLC add
  would put them over our max HTLC value", `channel.rs:5824-5829`).
  `splice_init` and `splice_ack` carry no field to change it (BOLT 2, bolts
  `1914628`). The channel's `ChannelDetails::inbound_htlc_maximum_msat` is the
  smaller of that cap and the value less both reserves
  (`lightning/src/ln/channel_state.rs:622`, `get_htlc_maximum_msat`).
  Inference: upstream, after an open of value V, no payment above about V
  crosses the channel in either direction, however much is spliced in. The
  acceptor's cap is by default the whole opening value of an unannounced
  channel (`unannounced_channel_max_inbound_htlc_value_in_flight_percentage:
  100`, `lightning/src/util/config.rs:268`), and LDK asks its counterparty to
  keep a reserve of 1% of the value, at least 1,000 sat
  (`their_channel_reserve_proportional_millionths: 10_000`, 272;
  `get_holder_selected_channel_reserve_satoshis`, `channel.rs:7130-7152`;
  `MIN_THEIR_CHAN_RESERVE_SATOSHIS`, 1028), each at `d7a9806` and `9080ec8ed`.
  LDK Node changes neither (`default_user_config`, `src/config.rs:594-610` at
  `5138502`). The wallet thus asks the LSP for a reserve, while the LSP, with
  `disable_client_reserve`, asks none of the wallet. On the harness a 53,900
  sat JIT channel read 52,900,000 msat, its value less the LSP's 1,000 sat
  reserve (2026-11-26).
- The rust-lightning fork's `wallet-0.3` at `d94367cbb` lets the cap
  follow splices. The sender stores the peer's
  `max_htlc_value_in_flight_msat` as received
  (`lightning/src/ln/channel.rs:4622`, 5422) and caps it at each funding's
  value where it uses it (`get_counterparty_max_htlc_value_in_flight_msat`,
  5498, in `get_channel_constraints`, 5754). At 100% the holder's own is
  `u64::MAX` (`get_holder_max_htlc_value_in_flight_msat`, 7228-7247),
  enforced as each funding's value (5477, 5946) against every funding an
  HTLC is validated for (8587). `ChannelCounterparty` reports the peer's
  as advertised (`outbound_max_htlc_value_in_flight_msat`,
  `lightning/src/ln/channel_state.rs:289`). LDK Node keeps 100% for an
  unannounced channel and debug-asserts it where it opens or accepts one
  (`src/event.rs:2275`, `src/lib.rs:1588`,
  `src/liquidity/service/lsps2.rs:1316`), and its LSPS2 service splices a
  buy only if the client's advertised cap carries it (`plan_jit_liquidity`,
  `lsps2.rs:1810`), each at LDK Node `681da29`. Inference: between two
  ends at 100%, a payment's limit is the channel's value less both
  reserves, whatever splices did to it. On the harness a 60,000 sat
  receive on a 53,900 sat JIT channel was spliced in and paid in full
  (2026-12-05).
- LDK Node's LSPS2 service answers `get_info` with the payment-size range
  from its configuration (`max_payment_size_msat`,
  `src/liquidity/service/lsps2.rs:701-718`) and checks its spendable coins,
  less the anchor reserve, only when the payment arrives, failing it back
  if they fall short: for an open (1253-1278) and for a splice (1529-1538,
  failed back at 1466-1479), at LDK Node `681da29`, read 2026-12-06.
  Inference: a quote says nothing about whether the LSP can fund the buy.
- LDK fails an intercepted HTLC back with `unknown_next_peer` whatever the
  cause (`fail_intercepted_htlc`, `lightning/src/ln/channelmanager.rs:7545`
  at `d7a9806`; the same at `v0.3-rc4` and main). lightning-liquidity's
  `channel_open_failed` fails a buy's HTLCs through it
  (`lightning-liquidity/src/lsps2/service.rs:1420-1461`), and LDK Node main
  calls that when an open fails (`fail_channel_open`,
  `src/liquidity/service/lsps2.rs:294-307` at `0fc5565`). bLIP-52 §5 and
  blips#65 ask for `temporary_channel_failure` on a disconnect or a failed
  negotiation, so LDK's open already departs from the bLIP there.
- The wallet does not have any code of its own to answer a splice, at
  `d7a9806` and LDK Node `179b4b2`: LDK handles `splice_init` itself
  (`internal_splice_init`, `lightning/src/ln/channelmanager.rs:13673-13729`),
  LDK Node turns LDK's `reject_inbound_splices` (default true,
  `lightning/src/util/config.rs:1152`) off (`src/config.rs:519`, or 605 at
  `ef03aee`), and an acceptor with nothing queued contributes nothing
  (`lightning/src/ln/channel.rs:13940`). LDK does not refuse a splice by
  channel type (`splice_channel`, `channel.rs:13209-13300`;
  `validate_splice_init`, 13774-13811), and its own tests splice zero-fee
  commitment channels (`lightning/src/ln/splicing_tests.rs:7820`). The
  claim-time fee check reads the invoice's payment metadata, not the channel
  (`src/event.rs:998-1040` at `b94c8d3`), and `accept_underpaying_htlcs` is a
  channel config override set when the channel is accepted (`event.rs:1764` at
  `b94c8d3`, 1642 at `179b4b2`. Both hold at `5138502` (2026-11-26), at
  `src/event.rs:1448-1503` and `2257`). Inference: the wallet checks the fee
  withheld over a splice as over an open.
- LDK persists a channel's config as `LegacyChannelConfig`, which left out
  `accept_underpaying_htlcs` and read it back as false
  (`lightning/src/util/config.rs:871` at `9080ec8ed`, as at `d7a9806`).
  LDK Node sets the flag only at accept (above), so after a restart the
  wallet refused every HTLC the LSP skimmed (`FinalIncorrectHTLCAmount`,
  `lightning/src/ln/onion_payment.rs:412-419` at `9080ec8ed`). The fork's
  `63710873e` writes and reads it as odd TLV 17 (`config.rs:833`, `860`),
  defaulting to false, so a channel persisted before it stays off.
  Upstream main (`6bc009479`, 2026-11-26) still reads it as false
  (`config.rs:899`), and only the fork claims TLV 17. Read 2026-11-27.
- A splice transaction is version 2 (`lightning/src/ln/interactivetxs.rs:323`
  at `d7a9806`), and so is an open's funding transaction. LDK Node's
  `create_funding_transaction` (`src/wallet/mod.rs:1919` at `0fc5565`) does
  not set a version, and `bdk_wallet` 3.2.0 defaults to 2
  (`src/wallet/mod.rs:1359-1365`). A zero-fee commitment is a TRUC
  transaction. BIP 431, rule 2: "Any TRUC transaction's unconfirmed ancestors
  must all be TRUC".
- LDK refuses to splice a channel that is not usable ("cannot be spliced as
  it is either pending open/close", `channel.rs:13242-13249` at `d7a9806`).
  It queues one splice behind one being negotiated
  (`splice_channel`, 13219-13241), and an acceptor disconnects on a
  `splice_init` while a splice is pending ("already has a splice pending",
  `validate_splice_init`, 13789-13794).
- lightning-liquidity's LSPS2 service, at `d7a9806`, advances a buy on
  `channel_ready` keyed by the buy's `user_channel_id`
  (`lightning-liquidity/src/lsps2/service.rs:1490-1574`). A buy already
  forwarded rejects it ("No forwardable payment available when moving to
  channel ready", 356-384). It emits one `OpenChannel` per buy (274-286). Its
  `intercept_scid_by_channel_id` maps a channel to one buy (596), and
  `remove_terminal_channel_state` prunes only that buy when the channel closes
  (647-665). LDK fails held HTLCs near their CLTV expiry
  (`lightning/src/ln/channelmanager.rs:16882`). Inference: a splice's
  `ChannelReady` carries the existing channel's id, so without a patch the new
  buy's payment waits until it expires, and every buy spliced into one channel
  but the last stays persisted after the channel closes.
- LDK Node main `0fc5565` (read 2026-11-22) opens a JIT channel of
  `amt_to_forward_msat` plus `channel_over_provisioning_ppm` of it
  (`src/liquidity/service/lsps2.rs`, the `OpenChannel` arm, 498-502).
- LDK Node `179b4b2` refuses zero-fee commitments on a bitcoind chain source
  older than v29: "v26 first shipped the `submitpackage` RPC, but we need v29
  to relay ephemeral dust" (`src/chain/bitcoind.rs:173-177`, or 250-254 at
  `ef03aee`). Bitcoin Core's own release notes are not yet checked.
  nixos-26.05's `bitcoind` is 31.1 (`nix eval nixpkgs#bitcoind.version` at
  this repo's `flake.lock`), which the harness runs.
- Upstream LDK Node dropped Electrum (`a030ec3`, ldk-node#1278, merged
  2026-12-09, read 2026-12-14). The reason given is "Up to version 1.6, the
  Electrum protocol only allows querying chain data by script", so "a third
  party can cheaply make us download arbitrarily many transactions on every
  sync, or grow a script's history beyond what servers are willing to serve,
  at which point syncing fails entirely." Re-adding Electrum waits for
  protocol v1.7's `blockchain.outpoint.*` methods. The wallet's LDK Node fork
  merges it at `7baa665`.
- LDK's Lightning sync over Esplora asks by transaction and outpoint: each
  watched transaction by txid (`get_merkle_block`), each watched output by
  outpoint (`get_output_status`), and a spending transaction by its txid
  (`lightning-transaction-sync/src/esplora.rs:293-356` at the fork's
  `c8c665d0a`, read 2026-12-14). Its other uses of scripts are local
  bookkeeping. BDK's on-chain sync still asks by script:
  `fetch_txs_with_keychain_spks` asks `/scripthash/<hash>/txs`, then
  `/scripthash/<hash>/txs/chain/<last_seen>` until a page holds fewer than 25
  transactions, from the first page on each call (bdk_esplora 0.22.2,
  `src/async_ext.rs:302-340`; esplora-client 0.12.3, `src/async.rs:490-493`).
  LDK Node syncs its on-chain wallet so (`src/chain/esplora.rs:233-245` at
  `7baa665`) and aborts a sync after 60 s
  (`DEFAULT_BDK_WALLET_SYNC_TIMEOUT_SECS`, `src/config.rs:44`). Blockstream
  electrs at `a5e1bd6ed` serves that history 25 transactions a page, and a
  page that scans more than `history_scan_limit` rows (100,000 by default)
  before filling fails with `TooBigHistory` (`src/rest.rs:1435`, 1467-1471,
  `src/new_index/schema.rs:996-1041`, and `src/config.rs:344`). With no chain
  source named, LDK Node with `chain-esplora` syncs from
  `https://blockstream.info/api` (`DEFAULT_ESPLORA_SERVER_URL`,
  `src/config.rs:141`, and `src/builder.rs:1770-1775`).
- Esplora's JSON for a transaction carries each input's witness as hex
  and, for a P2WSH spend, the witness script as assembly too (Blockstream
  electrs `a5e1bd6ed`, `src/rest.rs:231-238`, `TxInValue`'s `witness` and
  `inner_witnessscript_asm`). A one-byte push such as `OP_1NEGATE` prints
  as `OP_PUSHNUM_NEG1` and a space, so a witness script of them, in a
  branch that never runs, takes about 18 bytes of JSON for each of its
  bytes. A standard transaction
  weighs at most 400,000 WU and a standard P2WSH script is at most 3,600
  bytes (`MAX_STANDARD_TX_WEIGHT`, `MAX_STANDARD_P2WSH_SCRIPT_SIZE`,
  Bitcoin Core v32.1 `src/policy/policy.h:38, 60`), which fits 106 such
  inputs, about 6.9 MB of JSON for about 0.39 MB raw (derived 2026-12-16,
  not measured). A raw transaction is at most 4,000,000 bytes, as each
  byte weighs at least one of a block's 4,000,000 WU. bdk_esplora collects
  every script's history with `try_collect`, so one failed script fails
  the scan, and LDK Node then applies no update (bdk_esplora 0.22.3
  `src/async_ext.rs:360`; LDK Node `8902f23` `src/chain/esplora.rs:156-211`).
- The prevouts of a standard transaction stay small. An output is standard
  only as a known type, a bare multisig of at most 3 keys among them
  (`IsStandard`, `src/policy/policy.cpp:80-98` at v32.1), so the longest
  scriptPubKey a standard transaction can spend from a standard one is a
  1-of-3 bare multisig of uncompressed keys, 201 bytes. Each such input counts
  3 of the 2,500 legacy signature operations a transaction may have
  (`MAX_TX_LEGACY_SIGOPS`, `policy.h:46`; BIP 54, Specification: "If the total
  summed over all transaction inputs is strictly higher than 2500, the
  transaction is invalid", and "`CHECKMULTISIG` and `CHECKMULTISIGVERIFY`
  immediately preceded by `OP_1` through `OP_16` are counted as 1 to 16
  signature operations"), so it spends at most 833. esplora-client's
  per-transaction limit counts 44 bytes and the scriptPubKey for each prevout:
  about 0.23 MB for such a transaction, with about 60-byte signatures and the
  rest of its weight in P2WSH spends, and about 0.21 MB with 72-byte ones. The
  page limit counts the memory the prevouts hold. That is a 72-byte slot
  (64-bit) for each prevout a list has room for, the old slots too while a
  list doubles, and each script's bytes (`src/history.rs:46`, `:641-660` at
  the fork's `1dcd91d`). A P2WSH spend with a one-byte witness script weighs
  167 WU, a bare multisig one about 412 WU. The transaction holding the most
  spends just over 2,048 outputs, about 230 of them bare multisig and the rest
  P2WSH: about 0.40 MB held, 0.55 MB while its list doubles to 4,096 slots, so
  16 MiB holds about 41 of them. bkb `bkb_lookup_bip 54`, read 2026-12-16. The
  sizes are derived, not measured.
- Read 2026-12-18. Weight-only ceiling for the prevout-budget floor,
  independent of signature encoding: at Bitcoin Core's 400,000 WU
  `MAX_STANDARD_TX_WEIGHT` and 2,500 `MAX_TX_LEGACY_SIGOPS`, every input
  takes at least 41 non-witness bytes (164 WU), fitting at most 2,439
  inputs. Spending the maximum 833 1-of-3 uncompressed bare-multisig
  outputs (201 B, 3 sigops each), 1 1-of-1 uncompressed bare-multisig
  output (69 B, 1 sigop), and 1,605 34-byte P2WSH/P2TR outputs reaches at
  most 329,388 B under `esplora-client`'s per-transaction counter
  (`44 + script.len()`, `src/history.rs:630` at `1dcd91d`) and 651,180 B
  under its 64-bit page counter (6,144 slots of 72 B while doubling from
  2,048 to 4,096 plus the first 2,049 inputs' script bytes,
  `src/history.rs:46, 641-660`). The
  library sets the per-transaction floor at 640 KiB (655,360 B), above both
  ceilings, and requires the page budget to be at least the per-transaction
  budget. At LDK Node `cc477bc`, `onchain_wallet_sync_concurrency` is
  clamped to `MIN_ONCHAIN_WALLET_SYNC_CONCURRENCY..=MAX_ONCHAIN_WALLET_SYNC_CONCURRENCY`
  (1..=64, `src/config.rs:179-188, 911-913`).
- The wallet's Esplora bounds and raw walk come from forks, on branches that
  hold every rev this repo pins: esplora-client `bounds-0.12` `1dcd91d` (on
  v0.12.3, with `Builder::max_redirects`, `max_raw_response_size`,
  `max_response_size`, `max_error_message_len`, `max_history_prevout_bytes`,
  `max_history_page_prevout_bytes`, and a streamed history reader) and
  `bounds-0.13` `6ad2278` (on v0.13.0, the first four) of
  `github.com/amackillop/rust-esplora-client`; bdk_esplora `esplora-raw-walk`
  `1028b3f` of `github.com/amackillop/bdk` (on 0.22.3, with `TxSource::Raw`,
  `full_scan_with_source`, `sync_with_source`, and
  `ScanResponse::prevouts_dropped`), with `bdk_chain` and `bdk_core` from the
  same rev. LDK Node `c3eb0b6` takes them through
  `EsploraSyncConfig::onchain_wallet_tx_source`,
  `onchain_wallet_sync_concurrency` and `response_limits`, defaulting to JSON,
  4 requests and no limits, as before. Read 2026-12-16. Verified 2026-12-20 at
  LDK Node `f6de704`, bdk `1028b3f`, esplora-client `1dcd91d` / `6ad2278`, and
  `lightning-transaction-sync` from the rust-lightning fork rev `5db304c7b`:
  LDK Node forwards all six `response_limits` fields to the on-chain client
  (`bdk_client_builder`, `src/chain/esplora.rs:584-607`). It forwards the
  first four (`max_redirects`, `max_raw_response_size`, `max_response_size`,
  `max_error_message_len`) to the Lightning client (`ldk_client_builder`,
  `src/chain/esplora.rs:610-631`). Under `EsploraTxSource::Raw`, `bdk_esplora`
  reads script history via `scripthash_history` (`async_ext.rs:409-415`) and
  transaction summaries via `get_tx_summary` (`async_ext.rs:605-609`), both
  routed through chunk-streamed `read_history` (`1dcd91d`
  `src/async.rs:549-587, 590-619`) which does not check `max_response_size`,
  and fetches raw transactions via `get_tx` under `max_raw_response_size`
  (`async_ext.rs:584`, `1dcd91d` `src/async.rs:134-146, 316-318`). The only
  endpoints reading under `max_response_size` are fixed-shape or logarithmic
  in block transaction count. They are `/blocks` (`async_ext.rs:236-245`,
  `1dcd91d` `:709-719`, 10-15 `BlockInfo` header summaries, ~4-6 KiB),
  `/block-height/:h` (`async_ext.rs:273`, `1dcd91d` `:466-470`),
  `/tx/:txid/outspend/:vout` (`async_ext.rs:671`, `1dcd91d` `:395-402`;
  `rust-lightning` `5db304c7b`
  `lightning-transaction-sync/src/esplora.rs:312`, `6ad2278` `:467-474`),
  `/fee-estimates` (`ldk-node` `src/chain/esplora.rs:394`, `1dcd91d`
  `:649-651`), `/blocks/tip/hash` (`esplora.rs:101, 126, 197`, `6ad2278`
  `:545-549`), `/block/:hash/header` (`esplora.rs:275`, `6ad2278` `:421-424`),
  `/block/:hash/status` (`esplora.rs:276, 393, 429`, `6ad2278` `:431-434`),
  and `/tx/:txid/merkleblock-proof` (`esplora.rs:351`, `6ad2278` `:457-460`,
  one-tx BIP 37 `MerkleBlock`, <= ~1.3 KiB hex in a 4M WU block).
  `EsploraLimits::with_max_response_bytes` enforces a 64 KiB (65,536 B) floor
  above `/blocks` with headroom for extra server fields so a cap cannot pass
  start and fail every on-chain sync. (`submit_package` in `1dcd91d`
  `src/async.rs:421-449` calls `response.json()` directly and does not apply
  `max_response_size` to its 2xx body.)
- The wallet's parser of scanned payment text comes from a fork, on a branch
  that holds every rev this repo pins: bitcoin-payment-instructions
  `wallet-0.3` `50562a8` of
  `github.com/amackillop/bitcoin-payment-instructions`, on Forgejo `main`
  `9761188` (0.9.0-rc1). It gives a BIP 321 on-chain fallback the BOLT 11
  invoice's amount (`0913f94`), names what `WrongNetwork` found (`1aac542`,
  `b6a2af1`, `b8a0dc1`), holds a URI's `amount=` to its methods with no
  address (`44480de`, `5146cc5`), skips the LNURL override for a
  `bitcoin:` URI (`22b279d`, `5722580`), decodes hex escapes in a `pop`
  in either case (`d489461`), compares keys with escaped unreserved
  characters decoded and refuses a key a URI query cannot hold
  (`4f183dd`), ends a `bitcoin:` URI at its fragment (`b4c87fb`), refuses
  `req-label` and `req-message` (`b37e389`), and drops an optional `pop`
  that would open a browser (`50562a8`). Each is offered upstream from a
  branch of its own (spec 01, Evidence): `bip321-amountless-fallback`,
  `wrong-network-names-found`, `bip321-amount-binds-addressless-v2`
  (superseding `bip321-amount-binds-addressless`),
  `bitcoin-uri-skips-lnurl-v2` (superseding `bitcoin-uri-skips-lnurl`),
  `bip321-pop-hex-escapes`, `bip321-percent-decoded-keys`,
  `bip321-fragment-ends-query`, `bip321-req-label-message` and
  `bip321-pop-web-scheme`. Read 2026-12-21.
- With zero-fee commitments on, LDK Node's Esplora chain source submits a
  dummy TRUC package at start and fails the start on any error: a 404 is
  `ChainSourceNotSupported`, and anything else is `ConnectionFailed`
  (`validate_zero_fee_commitments_support`, `src/chain/esplora.rs:97-121` at
  `7baa665`, read 2026-12-14). Blockstream's electrs serves `POST
  /txs/package` since `5e36b935a` (2025-08-12), passing the package to
  bitcoind's `submitpackage` (`src/rest.rs:1686-1743` on `new-index` at
  `a5e1bd6ed`, 2026-12-03). nixpkgs' `blockstream-electrs`
  (0.4.1-unstable-2026-04-20) builds `503b740`, 94 commits past it, linked
  against nixpkgs' RocksDB 10.10.1. Against a regtest bitcoind 31.1
  (2026-12-14) it segfaulted in its startup compaction on four runs of four.
  Built with the RocksDB 10.4.2 its `rocksdb` crate bundles it started on
  three of three, and `POST /txs/package` took a v3 parent paying no fee with
  its child (`"package_msg": "success"`). `503b740` also asserts in
  `Mempool::remove` that every input of a transaction it evicts still has its
  edge (`src/new_index/mempool.rs:497`, read 2026-12-15), and its release
  profile aborts on a panic (`panic = 'abort'`, `Cargo.toml`). Upstream
  replaced the assertion with a warning in `919fed6bf` (2026-07-15,
  "fix(mempool): tolerate missing/foreign edges on eviction"). The harness
  builds `a5e1bd6ed` with the bundled RocksDB (`nix/esplora.nix`), which on
  2026-12-15 started on three of three and took the same package. LDK Node
  `514904c`'s integration tests on bitcoind 31.1 with zero-fee commitments on
  in every node (`--cfg zero_fee_commitment_tests`) ran against `503b740` with
  bundled RocksDB: each of the 144 nodes on Esplora passed the start check,
  packages reached bitcoind (its rejections came back, `TRUC-violation` among
  them), and 134 of 148 tests passed. The 14 failures are caused by the
  server, not by zero-fee commitments (2026-12-15). Run alone on Esplora with
  zero-fee commitments off, 11 of them failed against `503b740` and all 14
  passed against Blockstream electrs `a33e97e1a` (2021-02-20), the build LDK
  Node's tests run. A logged rerun of one failure showed electrs abort on that
  assertion. With zero-fee commitments on, all 14 passed against `a5e1bd6ed`,
  on Esplora and on bitcoind REST. Blockstream electrs's README at `503b740`:
  "Bitcoin Core (no `txindex` needed)". Its `doc/usage.md` runs bitcoind with
  `-txindex=0 -prune=0`.
- LDK Node's bitcoind chain source takes RPC credentials in both its modes,
  the REST one included (`set_chain_source_bitcoind_rpc` and
  `set_chain_source_bitcoind_rest`, `src/builder.rs:468-516` at `514904c`,
  read 2026-12-15). Bitcoin Core's `doc/JSON-RPC-interface.md`, Security (at
  `9344403`, read 2026-12-15): "Any client with valid RPC credentials should
  be treated as having significant control over both the Bitcoin Core node and
  the filesystem resources accessible by the `bitcoind` process". Of
  `-rpcwhitelist` and `-rpcwhitelistdefault`, "when using multiple wallets or
  sharing access with different users, these should not be considered robust
  security boundaries". It also says "**Do not enable RPC connections over the
  public Internet.** [...] the RPC interface has not been hardened to
  withstand arbitrary Internet traffic".
- Esplora's REST API may lose LDK's support: TheBlueMatt, on BDK adding a
  mempool.space client, "it probably makes sense to simply drop support for
  oldschool esplora after we get a spec that makes sense, especially if we
  can get rbitcoin to do whatever the New Thing is (I assume so) so we have
  multiple clients" (bitcoindevkit/rust-esplora-client#238, 2026-10-26).
  tnull "already started a branch to add rbitcoin as a chain source to LDK
  Node" (ldk-server#310, 2026-10-29).
- LDK Node `179b4b2` maps `enable_zero_fee_commitments` to LDK's
  `negotiate_anchor_zero_fee_commitments` (`src/config.rs:517-518`). On an
  inbound channel the opener's `open_channel` picks the type, and the flag
  only adds zero-fee commitments to the types the acceptor takes. LDK
  refuses a type with optional bits, with neither `static_remote_key` nor
  zero-fee commitments, with both anchor types, or with features the
  acceptor does not support (`channel_type_from_open_channel`,
  `lightning/src/ln/channel.rs:15857-15899` at `d7a9806`), and supports
  `anchors_zero_fee_htlc_tx` by default (`lightning/src/util/config.rs:273`),
  which LDK Node `179b4b2` leaves on. LDK Node's `OpenChannelRequest` handler reads the type only
  to size its anchor reserve (`src/event.rs:1560-1700`). The same holds at
  `5138502` (2026-11-26; `src/config.rs:603-604`; `src/event.rs:2175-2316`). Inference: the
  wallet accepts a `static_remotekey` or `anchors_zero_fee_htlc_tx` channel
  from the LSP, both of which carry a commitment feerate.
- LDK Node `179b4b2` fails back an inbound payment whose withheld fee is over
  the quote it bought before recording the payment: the check
  (`src/event.rs:920-952`) runs ahead of the payment store's insert
  (`src/event.rs:1079-1111`), so `fail_claimable_payment`'s update does not
  find a record, and an event is not queued. The only trace is a log line,
  until the wallet's fork's `PaymentReceiveFailed`, which reports it as
  `ExcessiveSkimmedFee` with the fee withheld and the limit. Re-read at
  `5138502` (2026-11-26): the check (`src/event.rs:1448-1506`) still runs
  ahead of the insert (`1636-1666`), and upstream main `0fc5565` still does
  not queue an event (its `HTLCHandlingFailed` arm, `src/event.rs:1974-1979`).
- LDK's `RouteParametersConfig::max_total_routing_fee_msat` bounds the fees of
  a route and of the paths tried on its retries. The docs warn that "values
  below a few sats may result in some paths being spuriously ignored"
  (`lightning/src/routing/router.rs:1340-1348` at `d7a9806`). A send that sets
  none gets "1% of the payment amount + 50 sats"
  (`RouteParameters::from_payment_params_and_value`,
  `lightning/src/routing/router.rs:935-938` at `1040fee89`, read 2026-12-04).
  LDK Node `ed9f725`'s `Bolt11Payment::send` passes the call's or the node's
  `RouteParametersConfig`, else its default (`src/payment/bolt11.rs:172-173`),
  which leaves the limit `None` (`router.rs:1420-1430`), and rust-lightning
  overrides that default only when the limit is set
  (`lightning/src/ln/outbound_payment.rs:1100-1105`). LDK Node `179b4b2`'s
  `Bolt11Payment::send` reports every failure LDK's sender returns but a
  duplicate, no route included, as `PaymentSendingFailed`, and records the
  payment as failed (`src/payment/bolt11.rs:276-298`). The fork's `4bd5aaa`
  reports no route as `RouteNotFound` instead (below). It refuses an invalid
  invoice or amount, and a stopped node, before that. On the harness, a node
  sending right after it starts, before its channel with the LSP is
  reestablished, fails with `RouteNotFound`.
- LDK Node `179b4b2`'s LSPS2 service opens a JIT channel with
  `create_channel_to_trusted_peer_0reserve` when `disable_client_reserve` is
  set (`src/liquidity/service/lsps2.rs:495`), documented as allowing "clients
  to try to steal your channel balance with no financial penalty, so this
  should only be set if you trust your clients" (`lsps2.rs:101-108`). LDK
  Server `d7e7a2e` exposes it as `[liquidity.lsps2_service]
  disable_client_reserve` (`contrib/ldk-server-config.toml:141-145`). Both
  hold at `5138502` (2026-11-26, `lsps2.rs:728`, `128-130`) and `421525d`
  (`contrib/ldk-server-config.toml:147-152`).
- LDK Node `179b4b2` updates its payment store before it queues the event for
  a claimed payment (`src/event.rs:1340-1393`: the store update, then
  `add_event` of `PaymentReceived`) and for a sent one (`PaymentSent` at
  `event.rs:1400-1470`), and marks a send failed before queuing
  `PaymentFailed` (`event.rs:1474-1525`). The paths that fail an inbound
  payment back mark its record failed without any event
  (`fail_claimable_payment`, `event.rs:679-696`). The wallet's LDK Node fork
  queues `PaymentReceiveFailed` for those (below). Re-read at `5138502`
  (2026-11-26), the ordering holds (`src/event.rs:1911-1960`, `1962-2032`,
  `2036-2087`), and fewer paths write the record: only the skimmed-fee
  refusals (`fail_claimable_payment`, `962-979`) and an unknown preimage
  (`1782-1807`) mark it failed, while a circular or duplicate payment, an
  unknown hash and an unknown required TLV leave it as it was (`1377-1394`,
  `1396-1409`, `1433-1444`, `1536-1548`). The fork's event covers all of them
  (`2103-2126`). Inference: a wallet that reads the store on each event, and
  takes failures from that event, sees every settlement and every failure
  without polling.
- Until 2026-12-15 the wallet's LDK Node was `21aee69` (read 2026-12-08) on
  the maintainer's fork (`github.com/amackillop/ldk-node`, branch
  `wallet-0.3`): upstream main `0fc5565` plus cherry-picked `ldk-node#1231`
  (`6d99f4d`, bumping LDK to v0.3.0-rc4), the `PaymentReceiveFailed` event
  (`Event` variant 255), splice min-depth knobs on `Config` and
  `LSPS2ServiceConfig` (applied on open and at `Node::start`, scoped to LSPS2
  client channels on the service), the hardened LSPS2 splice-in flow
  (per-attempt `user_splice_id`, startup reconciliation, `ReplayEvent` on
  persistence failure, replay-safe `ChannelClosed`, disconnect cancellation
  for unnegotiated splices, and `valid_until` deadline enforcement), and a
  `bdk_wallet = "=3.2.0"` pin (avoiding a 3.2.1 regression in 8 upstream
  wallet unit tests), and an LSPS2 service that splices a buy when the
  client's advertised in-flight cap carries it (`681da29`), and
  `set_gossip_source_rgs_with_timeout`, a builder option for the RGS download
  timeout (`1f28536`), `Node::sync_rgs` (`97ff84a`, joining a sync in flight
  since `477417e`), `Error::RouteNotFound` (`4bd5aaa`) and the LSPS2 offers
  the caller chooses from (`21aee69`), all changing nothing said to a peer. It
  resolves the maintainer's rust-lightning fork `d94367cbb`
  (`github.com/amackillop/rust-lightning`, branch `wallet-0.3`, based on
  upstream `0.3` head `97abf4cf1` / v0.3.0-rc4), which adds per-attempt
  `user_splice_id` (`u128`), `cancel_funding_contributed_for`,
  `splice_ack`/`tx_ack_rbf` abort cleanup, `InterceptedHTLCFailureReason`
  (`TemporaryChannelFailure` / `UnknownNextPeer`), persisted
  `pending_reestablish_forwards` (odd TLV `1_000_001`),
  `OutboundHTLCStateDetails::AwaitingCommitmentToRemoveSuccess` (variant 253),
  typed `LSPS2ServiceError`, `OutboundJITChannelState::PendingSplice` (tag
  253), persist-first forward and failure handling (with
  `settled_fee_payment_htlcs`, odd TLV `1_000_001`), `reconcile_on_startup`,
  `counterparties_awaiting_channel`, `channel_open_failed_for_channel`, and
  the in-flight cap that follows splices, with
  `ChannelCounterparty::outbound_max_htlc_value_in_flight_msat` at odd TLV
  `1_000_001` (`b0f7f31e7`..`d94367cbb`). The LSP runs `681da29` through LDK
  Server `ba5c446`. Text cited at `ed9f725` or `1040fee89` reads the same at
  these pins. The receive-failed commit does not change any message to a peer.
  `Event` variant 255 stays clear of the numbers upstream assigns next
  (`DecodeError::UnknownRequiredFeature` if read by an upstream build without
  draining the queue first), keeping the reason in memory until queued
  (`src/event.rs` at `ed9f725`) and reporting `Other` after a restart. Earlier
  fork history (`b94c8d3`, `ef03aee`, `5138502`, `6d07004`, `98e4856` on LDK
  `d7a9806` to `b1048f044`) is superseded by `wallet-0.3`.
- Since 2026-12-15 the wallet and the LSP both run LDK Node `8902f23` (read
  2026-12-15), on the same branch. Onto `21aee69` it brings upstream main
  `09dc294` and `ldk-node#1231` at `cedbb62` (LDK v0.3.0-rc5), with upstream's
  Electrum drop (`a030ec3`), so the wallet syncs over Esplora. It also brings
  `Config::contribute_only_to_own_splices` on rust-lightning `24fb1e247`'s
  per-splice RBF eligibility (`095dd55`), the caller's `our_to_self_delay`
  (`87ef9ed`) and a builder-sized network graph (`514904c`), the rustls
  provider as a default `aws-lc-rs` feature (`23d1c3b`), splice fee bounds,
  the most a splice-out can send and a way to leave coins out (`61567da`,
  `5acd42c`, `4ecf166`), `ChannelDetails::splice_details` (`ce38d19`), a
  caller's `user_splice_id` on splice calls and events (`7cf6e22`), opt-in
  events per on-chain wallet sync (`e644276`) and per splice-out status
  change, with `Node::splice_tx_status` (`7e27291`), and
  `existing_client_buys` (`8902f23`). It resolves rust-lightning `8653ce2e1`:
  v0.3.0-rc5 plus the fork's patches, the last of which broadcasts a splice
  whose `tx_signatures` a completed monitor update releases while the funding
  is unconfirmed. Text this spec cites at an earlier revision is read at that
  revision.
- Since 2026-12-16 the wallet runs LDK Node `c3eb0b6`, on the same branch:
  `8902f23` plus the Esplora response bounds and raw walk (Boundaries),
  with the esplora-client and bdk_esplora patches above. The LSP's LDK
  Server stays on `8902f23`, which syncs from bitcoind and needs neither.
- Since 2026-12-17 the wallet runs LDK Node `cc477bc`, on the same branch:
  `c3eb0b6` plus `OnchainPayment::list_unspent` (`0df5817`),
  `OnchainPayment::tx_status` (`24d07ec`),
  `OnchainPayment::max_send_amount` (`2f5f198`), and `min_confirmations`
  on `OnchainPayment::{send_to_address, send_all_to_address, max_send_amount}`
  (`cc477bc`; spec 03, Evidence). The LSP's LDK Server stays on `8902f23`.
- Since 2026-12-18 the wallet runs LDK Node `a85058b`, on the same branch:
  `cc477bc` plus `SqliteStore` durability (`journal_mode=WAL` and
  `synchronous=FULL`, verified on open and surfaced via
  `BuildError::KVStoreDurabilityModeUnsupported`, `f7598ba`, `131a147`,
  `a85058b`; spec 04, Evidence), `NetworkGraph::{node_count, channel_count}`
  (`57cb24e`), and `LSPS2Offer::allows_to_self_delay` (`6372e94`). The LSP's
  LDK Server stays on `8902f23`.
- Since 2026-12-20 the wallet runs LDK Node `a7bb688`, on the same branch:
  `a85058b` plus serialized `EventQueue` persistence (`f341db2`, cherry-picked
  from `lightningdevkit/ldk-node#1050` fixing `#1027`, and `a7bb688` testing
  that a stale write cannot overwrite a newer one; spec 04, Evidence). The
  LSP's LDK Server stays on `8902f23`.
- Later on 2026-12-20 the wallet moved to LDK Node `f6de704`, on the same
  branch, resolving rust-lightning `5db304c7b` (`wallet-0.3`, adding
  `ChannelManager::has_pending_inbound_payment`): `a7bb688` plus the durable
  `inbound_payments_by_hash` index, pre-`claim_funds` barrier, one-time
  startup backfill, and `Node::inbound_payment_by_hash` lookup API
  (`1487b44`, `f8012c7`, `079f322`, `f6de704`; spec 04, Evidence). The LSP's
  LDK Server stays on `8902f23` on rust-lightning `8653ce2e1`.
- Later on 2026-12-20 the wallet moved to LDK Node `c99d02a`, on the same
  branch: `f6de704` plus `Node::splice_in_with_inputs` (`90c1542`, exact
  confirmed-input coin selection refusing unavailable outpoints with
  `NodeError::InvalidOutpoint`, extended in `c354d16` with
  `ExpectedSpliceInContribution` and `NodeError::SpliceContributionMismatch`
  checked before locking inputs or committing to LDK),
  `Event::SpliceDiscarded` (`a45dcbd`, variant 249 with
  `SpliceDiscardReason` and optional `user_splice_id` at fork TLV
  `1_000_001`, refined in `149cec8` to suppress `Abandoned` on
  `FundingInfo::Contribution` so `SpliceNegotiationFailed` keeps its
  reason), and `Node::splice_request_pending` (`c99d02a`, exposing
  `ChannelManager::splice_request_pending` for startup reconciliation;
  spec 03, Evidence). The LSP's LDK Server stays on `8902f23` on
  rust-lightning `8653ce2e1`.
- Later on 2026-12-20 the wallet moved to LDK Node `e8d139d`, on the same
  branch, resolving rust-lightning `9eddac4ff` (`wallet-0.3`, adding
  `InboundHTLCStateDetails::AwaitingCommitmentToRemoveFulfill` at fork TLV
  253 in `dd6721a62` and fixing `UnilateralClose` / `Claim` broadcast tags
  in `9eddac4ff`): `c99d02a` plus `UnspentOutput::is_internal` (`db10ead`,
  exposing whether an unspent output belongs to BDK's
  `KeychainKind::Internal` used for send change and `OutputSweeper`
  sweeps), `OnchainSyncedTx` on `Event::OnchainWalletSynced` (`1cf0248` and
  `1d4800b`, optional odd TLV field `5` on variant 253 carrying each synced
  transaction's `direction` and `tx_type` directly from
  `update_payment_store`), broadcast-time `self_role` provenance facts
  (`272b09f` and `e8d139d`, mapping every LDK broadcast `TransactionType`
  except `Funding` directly before network broadcast so monitor claims
  classify before `SpendableOutputs` matures at `ANTI_REORG_DELAY`), and
  the `AwaitingCommitmentToRemoveFulfill` pin and async-flush consistency
  test (`214a95a`, `8c82984`; spec 03, Evidence). The LSP's LDK Server stays
  on `8902f23` on rust-lightning `8653ce2e1`.
- Later on 2026-12-21 the wallet moved to LDK Node `1567da0`, on the same
  branch and rust-lightning `9eddac4ff`: `e8d139d` plus `PaymentReceived`
  replay deduplication (`4d451b0`, `daf6fa6`, `c2e19a7`, replaced in
  `072d872` and `1567da0` by `StoredPaymentDetails` `emitted_claim_ids` at
  fork-private odd TLV `1_000_001`, upstream PR uses `11`, and
  `EventQueue::add_event_then` with `published_in_process_claims`; spec 01,
  Evidence). The LSP's LDK Server stays on `8902f23` on rust-lightning
  `8653ce2e1`.
- Later on 2026-12-21 the wallet moved to LDK Node `f8cb7a8`, on the same
  branch and rust-lightning `9eddac4ff`: `1567da0` plus `890a414`, which
  applies this node's own splice round to the on-chain wallet once the chain
  source accepts its broadcast, and `f8cb7a8`, which keeps every send from
  spending that round's outputs until an on-chain sync reports it (spec 03,
  Evidence). The upstream-PR branch `splice-applied-at-broadcast` carries
  both squashed as `7438c99` and `15568c8`, on upstream `a25352d`. The LSP's
  LDK Server stays on `8902f23` on rust-lightning `8653ce2e1`.
- On 2026-12-22 the wallet moved to LDK Node `c7cb3aa`, on the same branch and
  rust-lightning `9eddac4ff`: `f8cb7a8` plus the outbound double-pay guard
  (`49afe26` to `c7cb3aa`). A Lightning send is reserved in the payment store,
  with its attempt number at fork-private odd TLV `1_000_003`, before LDK sees
  it. The build settles the reservations LDK does not list. A removed send
  leaves a tombstone. Why an attempt failed is kept on its record at odd TLV
  `1_000_005` and read with `Node::payment_record`. A payment-path store call
  whose outcome is unknown fail-stops the node: `NodeError::FailStopped` on
  every send, `Node::fail_stop` naming the call, and the host's handler from
  `Builder::set_fail_stop_handler` called once before the node stops itself
  (spec 01, Failure Modes). The LSP's LDK Server stays on `8902f23` on
  rust-lightning `8653ce2e1`.
- On 2026-12-23 the wallet moved to LDK Node `45974b5`, on the same branch and
  rust-lightning `9eddac4ff`: `c7cb3aa` plus the lock-owner record (`c694ff0`
  to `45974b5`; spec 03, Evidence). The wallet records who holds each lock it
  takes for LDK in one store key, `input_owners`, and unlocks an output only
  once no owner lists it. A write of the owners, of the locks an owner change
  moved, or of the wallet's pending changes before a retirement, whose outcome
  is unknown, fail-stops the node as a payment-path one does. `FailStop` now
  names the record the call acted on as a `FailStopRecord` in place of its
  payment ID. The upstream-PR branch `splice-applied-at-broadcast` adds the
  record, and the test for a round applied after its splice locks, as
  `eb0733a` and `6f0b302` on `15568c8`. The fail-stop part needs the
  double-pay guard upstream first. The LSP's LDK Server stays on `8902f23` on
  rust-lightning `8653ce2e1`.
- On 2026-12-23 the wallet moved to LDK Node `5bad9b7`, on the same branch and
  rust-lightning `b050555cf`: `45974b5` plus that rust-lightning rev and a
  saved `reorg_test` case. `b050555cf` is `9eddac4ff` plus four commits of
  upstream PR #5181 (git.rust-bitcoin.org, open, with `c715a666d`,
  `bc43f1416`, `fa4396833` and `ad9aae59a`, not its last, which picks the
  outputs of a sweep at random), tests, and a fork change to when a batch is
  fee bumped (spec 03, Evidence). The sweeper now keeps a broadcast sweep
  until a replacement meets LDK's fee rule. Nothing serialized changes. The
  LSP's LDK Server stays on `8902f23` on rust-lightning `8653ce2e1`.
- On 2026-12-24 the wallet moved to LDK Node `a120285`, on the same branch
  and rust-lightning `b050555cf`: `5bad9b7` plus a test change (`0ef4d4e`)
  and three commits (`2373e8d` to `a120285`; spec 03, Evidence). A
  lock-owner record that does not decode, or was deleted, is now rebuilt from
  the locks, a failed read of it fails the build, and
  `Node::input_owners_report` says why it was rebuilt and which coins stay
  held. The record gains the `Unattributed` variant (`252`) and, beside it,
  the marker key `input_owners_written`. The LSP's LDK Server stays on
  `8902f23` on rust-lightning `8653ce2e1`.
- Later on 2026-12-24 the wallet moved to LDK Node `0624eff`, on the same
  branch and rust-lightning `b050555cf`: `a120285` plus eight commits
  (`a304302` to `0624eff`; spec 03, Evidence). `Node::splice_out_rounds`
  says of each round of a splice-out whether it can still confirm, the
  splice-out status change event is raised once more when a competing spend
  is 6 blocks deep, a splice-out that cannot be followed is cancelled
  unsigned, a maximum splice-out over too low a balance is
  `InsufficientFunds`, no splice watch lock is held across a store write, a
  claimable payment waits on fewer store reads, and `VssStore` runs its lazy
  removals one at a time (spec 05, Evidence). The splice watch gains each
  round's `user_splice_id` at fork-private odd TLV `1_000_001`; `a120285`
  reads such a record and drops the ids when it writes it again. The LSP's
  LDK Server stays on `8902f23` on rust-lightning `8653ce2e1`.
- Later on 2026-12-24 the wallet moved to LDK Node `66690f5`, on the same
  branch and rust-lightning `b050555cf`: `0624eff` plus seven commits
  (`063985f` to `66690f5`; spec 03, Evidence; spec 04, Evidence). `SqliteStore`
  deletes its lazy removals in one background transaction,
  `Node::splice_request_pending` takes the `user_splice_id` alone and answers
  for closed channels too, a failed splice is reported once LDK has saved the
  failure, no splice or fee bump of one is taken after a fail-stop, a
  splice-out's round belongs to one request and is signed only for the one on
  record, and `TestSyncStore`, which only tests run, finishes a change it has
  begun. Nothing serialized changes. The LSP's LDK Server stays on `8902f23` on
  rust-lightning `8653ce2e1`.
- On 2026-12-25 the wallet moved to LDK Node `815c1c3`, on the same branch and
  rust-lightning `b050555cf`: `66690f5` plus one commit (`815c1c3`; spec 03,
  Evidence; spec 04, Evidence). `OnchainPayment` gains
  `prepare_send_to_address`, `prepare_send_all_to_address`,
  `prepared_onchain_tx`, `broadcast_prepared_onchain_tx` and
  `best_block_height`, keyed by `OnchainOperationId` in the new
  `prepared_onchain_txs` KV namespace (fork-private TLV tags `1_000_002` up and
  amount enum variants `253` and `254`), `FailStopOperation` gains
  `PreparedOnchainTxWrite` and `PreparedOnchainTxPersist`, `Error` gains
  `CorruptPreparedOnchainTx` and `PreparedOnchainTxMismatch`, and direct sends
  and RBF bumps re-check the fail-stop under the wallet persister lock. The
  LSP's LDK Server stays on `8902f23` on rust-lightning `8653ce2e1`.
- Later on 2026-12-25 the wallet moved to LDK Node `a56fe9d`, on the same
  branch (`wallet-0.3`) and rust-lightning `b050555cf`: `815c1c3` plus one
  commit (`a56fe9d`; spec 03, Evidence). `OnchainPayment` gains
  `prepare_bump_fee_rbf` returning `DirectBumpOutcome` (`Prepared` or
  `FeeRateTooLow`), storing each prepared replacement record under
  `PreparedSendKind::BumpRbf` (fork-private enum tag `255`) in the existing
  `prepared_onchain_txs` KV namespace.
  `OnchainPayment::broadcast_prepared_onchain_tx` returns
  `PreparedBroadcastOutcome` (`Broadcast` or `Skipped`). `bump_fee_rbf` and
  `prepare_bump_fee_rbf` map `CreateTxError::CoinSelection` to
  `Error::InsufficientFunds`. `Node` gains `bump_splice_out_fee` returning
  `SpliceBumpOutcome` (`Bumped`, `FeeRateTooLow`, `NegotiationInProgress`, or
  `NotBumpable`). The LSP's LDK Server stays on `8902f23` on rust-lightning
  `8653ce2e1`.
- Later on 2026-12-25 the wallet moved to LDK Node `4cd3712`, on the same branch
  (`wallet-0.3`) and rust-lightning `b050555cf`: `a56fe9d` plus one commit
  (`4cd3712`). `Error` gains `CorruptPaymentRecord` (`src/error.rs:179`,
  `bindings/ldk_node.udl`), surfaced only from `Node::payment_record`
  (`src/lib.rs:3521-3527`) and `Node::inbound_payment_by_hash`
  (`src/lib.rs:3536-3544`, `src/payment/inbound_hash_index.rs:306, 311, 324`)
  via crate-private `DataStoreReadError` (`src/data_store.rs:28-55`) when a
  stored payment record, legacy-ID record, or inbound hash index entry cannot
  be decrypted or decoded, including `io::ErrorKind::InvalidData` reads (such
  as bad VSS decryption or decoding). All other read and write paths
  (`Bolt11Payment::send` reserve, `claim_for_id`, `remove_payment`, event
  handlers, and `list_payments`) still flatten corrupt reads to
  `Error::PersistenceFailed`, and startup backfill still returns
  `BuildError::ReadFailed`. No new KV namespace or TLV is added. The LSP's
  LDK Server stays on `8902f23` on rust-lightning `8653ce2e1`.
- On 2026-12-26 the wallet moved to LDK Node `e429267`, on the same branch
  (`wallet-0.3`) and rust-lightning `b050555cf`: `4cd3712` plus one commit
  (`e429267`). `Event::ChannelClosed` gains `last_local_balance_msat` and
  `channel_funding_txo` (`src/event.rs`, TLVs `1_000_001` and `1_000_003`),
  and `OnchainSyncedTx` gains `payment_id` (TLV `1_000_001`). Each decodes as
  `None` from earlier bytes. `OnchainPayment::tx_wallet_delta`
  (`src/payment/onchain.rs:226`) returns a `WalletTxDelta` (sent, received,
  fee when every prevout is known, canonical status). The wallet graph now
  receives the sweeper's spendable prevouts, at startup for every tracked
  output and before a sweep broadcast for those it spends
  (`src/wallet/mod.rs:419-509`). The LSP's LDK Server stays on `8902f23` on
  rust-lightning `8653ce2e1`.
- On 2026-12-26 the wallet moved to LDK Node `24ebaacc`, on the same branch
  (`wallet-0.3`) and rust-lightning `b050555cf`: `e429267` plus one commit
  (`24ebaacc`). `Bolt11Payment::estimate_routing_fee` and
  `estimate_routing_fee_using_amount` (`src/payment/bolt11.rs:937,948`) run
  the node's router over the local graph, the invoice's route hints and the
  usable channels, and return the route's total fee in msat. They do not send,
  reserve or record anything. They apply `RouteParametersConfig` as a send
  does, answer `RouteNotFound` when the router finds no route, and do not
  reject an expired invoice. The LSP's LDK Server stays on `8902f23` on
  rust-lightning `8653ce2e1`.
- On 2026-12-26 the wallet moved to LDK Node `a68c67c`, on the same branch
  (`wallet-0.3`) and rust-lightning `b050555cf`: `24ebaacc` plus one commit
  (`a68c67c`). `Node::inbound_payments_by_hash` (`src/lib.rs:3557`) looks up a
  batch of payment hashes and returns one `payment::InboundPaymentBatchItem`
  per hash, in order. It is read-only. Unlike `inbound_payment_by_hash`, it
  leaves a stale pre-claim barrier in place. A corrupt entry is that item's
  `CorruptRecord`, a store failure fails the batch with
  `Error::PersistenceFailed`, and the items are not a point-in-time snapshot.
  The LSP's LDK Server stays on `8902f23` on rust-lightning `8653ce2e1`.
- RUSTSEC-2026-0543 (2026-09-14, informational "unmaintained", no patched
  version; chronotope/chrono#1768) marks every chrono release unmaintained,
  with jiff and time as alternatives. The wallet does not depend on chrono:
  LDK Node `179b4b2` does (`Cargo.toml:116`, or 117 at `ef03aee`), for log
  timestamps (`src/logger.rs:19`), and so does lightning-liquidity at
  `d7a9806` (`Cargo.toml:32`), for LSPS0 timestamps
  (`src/lsps0/ser.rs:239-274`). No issue or pull request on either repository
  replaces it (GitHub search, 2026-11-17). `deny.toml` ignores the advisory by
  ID and bans chrono under any other parent. Both go when LDK drops chrono.
- LDK Node `179b4b2`'s SQLite store comes from `rusqlite` 0.31 with SQLite
  bundled (`Cargo.toml:109`), and the SQLite it bundles is under
  RUSTSEC-2026-0459, fixed in `libsqlite3-sys` 0.39 for `rusqlite` 0.41. Its
  filesystem store (`build_with_fs_store`, `src/builder.rs:791`) does not need
  SQLite. The wallet used the filesystem store while on `rusqlite < 0.40`. At `ef03aee` the
  range is `>=0.31.0, <0.40.0` (`Cargo.toml:110`), still short of 0.41, and
  the filesystem store is at `src/builder.rs:811`. From `666399f`, in
  `c3eb0b6`, the SQLite store is on sqlite-thin instead, which builds on the
  patched SQLite and is the wallet's default (spec 04, Evidence).
- LDK 0.3 (branch `0.3`, `19d8185`, 2026-11-16) splits the splice depth by
  contribution. `ChannelConfig::inbound_splice_min_depth` is for "a splice
  which we do not contribute any inputs or outputs to" and
  `outbound_splice_min_depth` for one "which we contribute inputs or outputs
  to", both defaulting to 6 (`lightning/src/util/config.rs:650-665`). The
  effective depth is the maximum over the sides that contribute, starting from
  0 (`splice_minimum_depth`, `lightning/src/ln/channel.rs:5125-5140`).
  "Setting this to zero means ... RBFing splices will not be possible", and
  RBF is refused when either is 0 (`channel.rs:13423-13429`, or 13577-13593 at
  `1040fee89`, where a channel opened at zero confirmations refuses it too,
  and spec 03, Evidence).
- ldk-node#1231, "Bump LDK to v0.3.0-rc4", open, opened 2026-11-11: "LDK's new
  splice min-depth `ChannelConfig` fields are filled with their defaults" (6
  and 6). LDK Node `ed9f725` (2026-12-02) exposes `inbound_splice_min_depth`
  and `outbound_splice_min_depth` on `Config`, `ChannelConfig`, and
  `LSPS2ServiceConfig` (applying them to new channels and to existing channels
  at `Node::start`, scoped to LSPS2 client channels on the service). LDK
  Server `86a22ab` exposes both under `[liquidity.lsps2_service]`, keeping
  non-client channels at `(6, 6)`. The depths each end sets are under "Zero
  confirmations, and whose trust it is" above, and in spec 03.
- bLIP-55 (LSPS5), Active: "If the LSP needs some action from the client,
  but the client is not currently connected to the LSP, the LSP contacts all
  registered webhooks" ("Webhook Registration API"). Its notification methods
  are `webhook_registered`, `payment_incoming`, `expiry_soon` ("within 24
  blocks of being timed out, and the timeout would cause a channel
  closure"), `liquidity_management_request` ("by closing one or more of the
  channels it has with the client, or by splicing out") and
  `onion_message_incoming` ("Webhook Notification Methods"). Each
  notification is signed with the LSP's node key, and the delivery service
  "MUST validate the signature". On privacy: "if the client is open-source,
  then the URL naming scheme would also be revealed", hence the client
  signature or 256-bit token ("Client: Webhook URL Schema"). bkb
  `bkb_lookup_blip 55`.
- LSPS5 is implemented in `lightning-liquidity` (bLIP-55, "Reference
  Implementation"). LDK Node's integration is ldk-node#993, open since
  2026-07-17: client calls on `Node::liquidity().lsps5()`, and a service
  that holds an HTLC to an offline client's private channel "for up to 10
  seconds while the client connects, then forwarded, or failed back".
- LDK moved splicing off the provisional feature bit: "LDK #4387 switches the
  splicing feature flag from the provisional bit 155 to the production bit
  63. LDK v0.2 used bit 155, which Eclair also uses for a custom,
  Phoenix-specific splice". Optech Newsletter #392, 2026-02-13.
- rbitcoin, read 2026-11-23. Release v0.9.2 (`85b591a`, 2026-11-12) is on
  patch line v0.9.x, cut from 0.9.0. Master is 0.9.99. MIT OR Apache-2.0. The
  tag is unsigned, the release carries unsigned SHA256SUMS and no
  attestations, and signed binaries are planned for 1.0 (SECURITY.md).
  Building its flake at `85b591a` reproduced `SHA256SUMS.linux-musl` byte for
  byte. The default mainnet milestone skips scripts at or below Core 32.1's
  assumevalid block when two header lookups match, with no parent walk or
  burial. `--milestone 0` checks every script, and signet checks every script
  by default (`docs/operator/mainnet.md`). Its README (read 2026-11-16)
  describes "a pure-Rust consensus/script path" and says "first-party code is
  AI-written".
- rbitcoin v0.9.2 refuses a zero-fee commitment package on every path. RPC
  submit only allows nVersion 1 and 2 (`rpc_tx_version_nonstandard`,
  `crates/rbitcoin-rpc/src/methods/mempool.rs:892`). Its mempool rejects the
  0-sat P2A anchor as `dust` from P2P and from Electrum `broadcast_package`.
  `getnetworkinfo.version` is a fixed 190000, below LDK Node's v29 gate
  (`src/chain/bitcoind.rs:173-177` at `179b4b2`). On the harness (2026-11-23),
  LDK Server `179b4b2` refused to start on its RPC, and the LSP's force-close
  package was rejected over P2P, Electrum and RPC alike. Master `c616c42`
  (2026-11-22) carries TRUC and ephemeral spends (#1407), v3 RPC submit
  (#1160) and `--rpc-client-version` (#1159). With `--rpc-client-version
  310000` the harness e2e passed with LDK Server on its RPC, and a force-close
  relayed to Bitcoin Core 31.1 as a 1p1c package and confirmed.
- On the harness (2026-11-23), the wallet's e2e passes unchanged against
  rbitcoin v0.9.2's Electrum, which announces protocol 1.4 to 1.6
  (`server.version` returns "1.6").
- On the harness (2026-11-23), LDK Server `179b4b2` force-closed a zero-fee
  commitment channel through Bitcoin Core 31.1's `submitpackage`. The
  commitment (v3, fee 0, a 0-sat P2A anchor) and its child (v3, 349 sat)
  entered the mempool as one chunk and confirmed in the same block.
- Global signet at height 332,156, synced side by side on one host
  sharing CPU and disk, so the times are contended (2026-11-23): rbitcoin
  0.9.2 with `--sh-index` used 25 GB and about 70 min, with 311 MiB
  resident at the tip and 2.2 GiB at the highest sample. Bitcoin Core 31.1
  with `-txindex` used 30 GB, 2.1 GiB at the tip, and 95 min with one
  restart. Fulcrum 2.1.4 used 13 GB and 3.5 GiB at the tip, likely mostly
  cache (inference), and finished 2 s after Core.
- rapid-gossip-sync-server at `3980d6e` (its main on 2026-12-06, committed
  2026-09-15), the revision the harness builds from `flake.nix`: MIT OR
  Apache-2.0, not in nixpkgs, built on `lightning` 0.1 (`Cargo.toml`).
  It stores gossip in PostgreSQL, checks each announced channel's funding
  against blocks from bitcoind's REST interface (`src/verifier.rs:85-103`,
  `src/config.rs:109`), and takes gossip from the peers in `LN_PEERS`,
  dialling a mainnet node when that is unset (`src/config.rs:374-376`).
  Read 2026-12-06.
- The server takes its first snapshot once gossip settles: a 5 s window
  with fewer than 20 new messages, after it has seen an announcement and
  more than one update (`src/tracking.rs:123`). After that it snapshots
  only at each multiple of `RAPID_GOSSIP_SYNC_SERVER_SNAPSHOT_INTERVAL`,
  which defaults to three hours and must be a multiple of it
  (`src/config.rs:25, 46-52`, `src/snapshot.rs:25-61`). A channel enters a
  snapshot only once the server's graph holds its announcement and an
  update in each direction (`src/lookup.rs:135`). Inference: a server
  started before a channel's gossip reaches it can leave the channel out
  for up to three hours, so the harness starts it once the channel is in
  its peer's graph both ways. Read 2026-12-06.
- The server does not serve HTTP. It writes each snapshot as
  `symlinks/<timestamp>.bin`, version 2 under `symlinks/v2/`, with `0.bin` the
  whole graph (`src/snapshot.rs:164-200`). LDK Node fetches
  `<url>/<timestamp>`, `0` on a cold start (`src/gossip.rs:80` at `681da29`),
  so the harness serves `symlinks/v2/` through nginx with the suffix added. On
  the harness (2026-12-06), `/0` is a version 2 snapshot that holds the
  payer's announced channel.
- LDK Node `477417e` syncs RGS in a background task that `start` spawns: at
  once, then every hour (`RGS_SYNC_INTERVAL`, `src/config.rs:181`;
  `src/lib.rs:483-519`). Each download has 5 s (`RGS_SYNC_TIMEOUT_SECS`,
  `src/config.rs:203`) unless the builder sets another
  (`set_gossip_source_rgs_with_timeout`, `src/builder.rs:521`), and a failure
  is only logged (`src/lib.rs:508-514`). `start` neither waits for the first
  sync nor reports it. With RGS as the gossip source, the node ignores gossip
  from its peers (`IgnoringMessageHandler` as the route handler,
  `src/builder.rs:2483-2485`). On the harness (2026-12-06), `tenderd` applies
  the snapshot as it starts: "Processing RGS update from 1796558400 with 2
  nodes, 1 channel announcements and 2 channel updates."
- The fork's `Node::sync_rgs` (`97ff84a`) syncs at once and returns the
  result: `NotRunning` on a stopped node, `GossipUpdateTimeout` for any
  failed request (a refused connection included), `GossipUpdateFailed`
  for a non-200 answer or a snapshot that does not apply. A lock in the
  RGS gossip source, held for a whole sync, makes it wait out a sync in
  flight, and the fork's `477417e` then returns that sync's outcome
  rather than syncing again. Its test (`sync_rgs_reports_its_outcome`)
  checks both outcomes, and that a call made while the background sync
  waits on the server sends no request of its own.
- Upstream LDK Node turns every `RetryableSendFailure` other than
  `DuplicatePayment` (`RouteNotFound`, `PaymentExpired`,
  `OnionPacketSizeExceeded`) into one `Error::PaymentSendingFailed`, after
  recording the payment failed (`src/payment/bolt11.rs:228-249` at upstream
  main `6e2c21e`), so its caller cannot tell no route from the others. The
  fork's `4bd5aaa` returns `Error::RouteNotFound` for `RouteNotFound` on a
  bolt11 or spontaneous send, still recording the payment failed first. LDK's
  router reports that there is no route without saying whether a fee limit or
  a channel's liquidity ruled the routes out.
- An RGS client records a snapshot's timestamp only once the snapshot holds an
  update. A snapshot without one returns before
  `set_last_rapid_gossip_sync_timestamp`
  (`lightning-rapid-gossip-sync/src/processing.rs:357-359, 488` at
  `d94367cbb`). Inference: on a network whose snapshot has no update, the
  wallet syncs again before each send.
- A full snapshot from `rapidsync.lightningdevkit.org` took 9 to 68 s to
  download on an ESP32-P4 over Wi-Fi, so LDK Node's 5 s timeout failed
  every first sync, and 120 s let one finish in 18 s (the commit message of
  `1f28536`, "Let the builder set the RGS download timeout", on the LDK
  Node fork's `wallet-0.3`, measured 2026-11-17).
- LDK's `NetworkGraph::new` reserves room for 20,000 nodes and 63,000 channels
  on mainnet and none on other networks. `with_capacity` takes the counts
  (`lightning/src/routing/gossip.rs:1778-1818` at rust-lightning `8653ce2e1`).
  LDK Node `c3eb0b6` uses `with_capacity` with the counts
  `Builder::set_network_graph_capacity` sets, and `new` otherwise, only for a
  graph its store does not hold. One read back is sized from its contents
  (`src/builder.rs:762-770, 2175-2187`). Read 2026-12-16. On an ESP32-P4 with
  32 MB of PSRAM, the mainnet reservation alone failed to allocate (the commit
  message of `514904c`, "Let the builder size a new network graph", on the LDK
  Node fork's `wallet-0.3`).
- rust-lightning `c541875f2` (in `9eddac4ff`, on the fork's `wallet-0.3`) adds
  `compact-graph`, off by default (`lightning/Cargo.toml:28-29`). It drops
  `ChannelUpdateInfo`'s `repr(C, align(32))` and `ChannelInfo`'s
  `repr(align(128), C)` and does not change anything else
  (`lightning/src/routing/gossip.rs:903-904, 1013-1014`). On x86_64 that takes
  `ChannelInfo` from 384 to 216 B and `ChannelUpdateInfo` from 64 to 40 B (its
  commit message). Both are stored field by field with `write_tlv_fields!`
  (`:943-957`, `:1130-1144`), so a graph written under one layout reads back
  under the other. Outside tests, no code in `lightning`,
  `lightning-rapid-gossip-sync` or `lightning-background-processor` reads
  either struct's size or alignment, and Rapid Gossip Sync fills the graph
  through `NetworkGraph`'s methods. The 141 `routing::` lib tests pass at
  `9eddac4ff` with and without it. Read and run 2026-12-21. `tender-node`'s
  `compact-graph` asks crates.io for `lightning` with the feature, and the
  root `[patch.crates-io]` makes that LDK Node's. Cargo unifies features
  across a build, so the layout applies to the whole app.
- cargo-hakari 0.9.39, the flake's, unions a member's non-default features
  into the workspace-hack, and `cargo hakari verify` fails on any dependency
  built with two feature sets (hakari 0.18.0, `src/verify/mod.rs:41-60`). So
  `.config/hakari.toml` keeps `lightning` out of hakari's traversal, which
  verify honours (`src/hakari.rs:382-393`). The entry needs its `version`:
  guppy 0.19.0 defaults it to `VersionReq::STAR`
  (`src/graph/summaries/package_set.rs:235-236`), which matches no
  prerelease, and `lightning` is `0.3.0-rc5`. Sources read at tag
  `cargo-hakari-0.9.39` on 2026-12-21. Hakari then leaves
  `lightning` out of the workspace-hack, so the hack names it by hand with
  the `dnssec` that bitcoin-payment-instructions turns on: without it,
  `tender-regtest`, which reaches `lightning` only through LDK Node, builds
  it and the LDK crates above it a second time (its clippy check, rebuilt
  alone, 21 s rather than 5 s). Measured 2026-12-21.
- LDK signs a channel's announcement at 6 confirmations
  (`lightning/src/ln/channel.rs:13218`) and leaves route hints out of an
  invoice once any announced channel has 7: "If any public channel exists,
  return no hints and let the sender look at the public channels instead"
  (`lightning/src/ln/invoice_utils.rs:395-408`), both at rust-lightning
  `d94367cbb`. On the harness (2026-12-06), the payer's invoice over its
  announced channel at 7 confirmations has no `r` field.
- orange-sdk `main` at `4acb3bc` (2026-11-05): not on crates.io. The last tag
  is `v0.1.0-alpha.1` (2025-09-15). It builds its Spark wallet with
  `spark_config: None`, i.e. the default hosted operators on every network.
- Checked on GitHub on 2026-12-07: Channel Splicing (lightning/bolts#1160)
  merged 2026-03-23 and zero-fee commitments (lightning/bolts#1228) merged
  2026-05-04, so neither has a row in Beyond the BOLTs and bLIPs.
  `option_zero_reserve` (lightning/bolts#1140) and the LSPS2 splice option
  (lightning/blips#65, head `d96ea05`, last updated 2026-07-20) are open. BOLT
  2 at `1914628`: the receiver of `open_channel` "MUST fail the channel if:
  ... `dust_limit_satoshis` is greater than `channel_reserve_satoshis`". It
  also says "MUST NOT send `tx_init_rbf` if `option_zeroconf` has been
  negotiated", and "If `option_zeroconf` has been negotiated: SHOULD send
  `splice_locked` immediately after exchanging `tx_signatures`". For
  `max_htlc_value_in_flight_msat` it has a receiver's "MAY fail the channel if
  ... it considers `max_htlc_value_in_flight_msat` too small" and no upper
  bound. A search of the BOLTs and bLIPs pull requests and issues found
  nothing for a row marked "None found".
- Read 2026-12-13. BIP 325, "Genesis Block and Message Start": "The genesis
  block is the same for all signet networks, whereas the message start is
  defined as the first four bytes of the sha256d of the challenge script as a
  single data push (see below)". The genesis block's hash is
  `00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6`. bkb
  `bkb_lookup_bip 325`. BOLT 2, "The `open_channel` Message": "The
  `chain_hash` value denotes the exact blockchain that the opened channel will
  reside within. This is usually the genesis hash of the respective
  blockchain." bkb `bkb_search`, BOLT 2. rust-bitcoin 0.32.102, which the
  wallet's `Cargo.lock` resolves, makes `ChainHash::SIGNET` that genesis hash
  (`src/blockdata/constants.rs:212-215`, 226-233). At rust-lightning
  `d94367cbb`, the channel manager's chains are its one chain hash
  (`get_chain_hashes`, `lightning/src/ln/channelmanager.rs:18025-18027`). A
  peer whose `init` names networks, none of them its own, is disconnected
  (`lightning/src/ln/peer_handler.rs:2283-2299`). An RGS snapshot whose chain
  hash is not the network graph's is refused
  (`lightning-rapid-gossip-sync/src/processing.rs:81-90`). BOLT 11's signet
  prefix is `lntbs` (spec 01, Evidence).
- Read 2026-12-18. bLIP-52, "1. API Information": "`max_client_to_self_delay`
  is a maximum number of blocks that the client is allowed to set its
  `to_self_delay` parameter. The client-side `to_self_delay` is the delay
  imposed on the LSP to recover the funds in case the LSP has to perform a
  unilateral close on the channel and defines the security of the client
  against malign or hacked LSPs." And "5. Channel Opening And Forwarding":
  "The client-provided `to_self_delay` is less than or equal to the
  agreed-upon `max_client_to_self_delay`." bkb `bkb_lookup_blip 52`.
- Read 2026-12-18. At rust-lightning `8653ce2e1`, `BREAKDOWN_TIMEOUT` is
  `6 * 24` (144 blocks, `lightning/src/ln/channelmanager.rs:3295`) and
  `MAX_LOCAL_BREAKDOWN_TIMEOUT` is `2 * 6 * 24 * 7` (2,016 blocks, `:3298`);
  `ChannelHandshakeConfig::our_to_self_delay` defaults to `BREAKDOWN_TIMEOUT`
  (`lightning/src/util/config.rs:56, 271`) and is enforced
  `>= BREAKDOWN_TIMEOUT` (`lightning/src/ln/channel.rs:4312, 4816`), while an
  opener caps its peer's delay at `min(their_to_self_delay,
  MAX_LOCAL_BREAKDOWN_TIMEOUT)` (`channel.rs:5344`, default 2,016 at
  `util/config.rs:401, 415`). At LDK Node `6372e94`,
  `Config::our_to_self_delay` (`src/config.rs:426`) overrides
  `channel_handshake_config.our_to_self_delay` (`src/config.rs:679-681`),
  `Builder` rejects values below `BREAKDOWN_TIMEOUT` with
  `BuildError::InvalidToSelfDelay` (`src/builder.rs:246, 1621-1628`), the
  LSPS2 service clamps `their_to_self_delay` per channel to
  `max_client_to_self_delay` (`src/liquidity/service/lsps2.rs:1361-1368`),
  `allows_to_self_delay` checks
  `u32::from(our_to_self_delay) <= params.max_client_to_self_delay`
  (`src/liquidity/client/lsps2/state.rs:531-535`), exposed publicly as
  `LSPS2Offer::allows_to_self_delay`
  (`src/liquidity/client/lsps2/mod.rs:187-189`),
  `Bolt11Payment::lsps2_offers` (`src/payment/bolt11.rs:704-711`, delegating
  to `LSPS2Client::lsps2_offers` at `src/liquidity/client/lsps2/mod.rs:477-490`)
  returns the menu unfiltered, and `buy_offer` rejects an offer failing
  `allows_our_to_self_delay` with `Error::LiquidityToSelfDelayTooHigh`
  (`src/liquidity/client/lsps2/mod.rs:505-512`, `src/error.rs:141`).

- Read 2026-12-23, at LDK Node `5bad9b7` on rust-lightning `b050555cf`. LDK
  Node drops `BumpTransactionEvent::ChannelClose`, the only way a zero-fee
  commitment is broadcast, for a peer in `trusted_peers_no_reserve`
  (`src/event.rs:3741-3757`), whose documentation says "we won't take any
  action to get the required channel closing transactions confirmed
  ourselves" (`src/config.rs:559-568`). For any other peer it spends "*any*
  on-chain funds available", and the reserve it holds back is
  `per_channel_reserve_sats` for each channel (`src/config.rs:569-587`,
  `src/lib.rs:3870-3901`), 25,000 sat unless set. Inference: an empty list
  and a value of 0 hold no reserve and still get a close out. The coins it
  offers include locked ones, as a close "may not wait for a funding that is
  still being negotiated", and must be confirmed and unspent
  (`src/wallet/mod.rs:3500-3511`). BDK counts a coin as spent once a
  transaction the wallet has synced spends it, confirmed or not (bdk
  `1028b3f`, `crates/chain/src/tx_graph.rs:1275-1285`). ldk-node#1219
  reports the dropped close, and ldk-server#322 lets an operator set the
  per-channel reserve.
- Read 2026-12-23, at rust-lightning `b050555cf`, under `lightning/src/`
  unless the path names another crate. A close of a channel with an anchor is
  handed over as that event (`chain/onchaintx.rs:711-725`). The commitment and
  its child are broadcast in one call
  (`events/bump_transaction/mod.rs:539-545`), and neither is broadcast when
  coin selection fails at the target rate on a zero-fee commitment
  (`:401-418`). The child may weigh at most 1,000 vB (`:392`,
  `ln/chan_utils.rs:103`), so many small coins can fail where one of their
  total would not. The event is raised again when a sync sees a new tip
  (`chain/package.rs:1512-1518`), at start and every 30 s
  (`lightning-background-processor/src/lib.rs:1016-1017`, `:169`,
  `:1376-1382`), from a claim saved with the channel monitor
  (`chain/onchaintx.rs:385-389`). The target is LDK Node's 6-block estimate
  while either side's current or previous commitment holds a payment, or a
  revoked one is on chain, and its 12-block one otherwise
  (`chain/channelmonitor.rs:3485-3515`, LDK Node
  `src/fee_estimator.rs:104-111`). A bump over an estimate that has not risen
  adds 25%, to at most 5 times the estimate at that step, and never lowers the
  target (`chain/package.rs:1592-1622`). LDK Node holds each estimate to 2,000
  sat/vB (`src/fee_estimator.rs:17-22`), so the target can reach 10,000
  sat/vB. Inference: the target rises while the wallet has no coins and
  nothing is broadcast.
- Inference from the two entries above: once the wallet has synced the
  child, the coin it spends is no longer offered, so a wallet with no other
  confirmed coin can neither raise the close's fee nor send it again.
- Read 2026-12-23, at rust-lightning `b050555cf`, under `lightning/src/`. A
  channel monitor closes the channel on its own commitment for a sent payment
  3 blocks past its expiry, or a received one whose preimage it holds from
  36 blocks before it on, and not once a spend of the funding has confirmed
  (`chain/channelmonitor.rs:326, 339, 6481-6541`). The channel manager then
  drops the channel (`ln/channelmanager.rs:14738-14766`), answers the peer's
  `channel_reestablish` for it with an invalid one "to force channel closure"
  (`:14241-14264`), and an LDK peer closes on that
  (`ln/channel.rs:11164-11169`). `panic_on_stale_state` needs the channel
  still present (`:11172-11188`). A claim on an output that another
  transaction spent is dropped after the reorg delay
  (`chain/onchaintx.rs:1099-1122`). Inference: a close queued from a stale
  store loses to the honest LSP's own once that confirms.

## Open Questions

- **The LSP's patches.** The splice branch of the LSPS2 service, which
  ldk-node#763 tracks and which is gated on lightning/blips#65. Settled when
  it lands in LDK Node. The LSP carries its own patch until then.
- **The in-flight cap across splices.** Upstream LDK fixes each end's
  `max_htlc_value_in_flight_msat` at the opening value, so a splice adds
  capacity no payment above that value can use. The rust-lightning patch
  the wallet and the LSP carry (Constraints) lets a cap of 100% follow
  each funding, and is offered upstream, where whether `u64::MAX` at 100%
  is LDK's default or an option is the maintainers' question. A cap below
  100% stays fixed at a share of the opening value. A cap of 100% needs no
  message change, since BOLT 2 sets no upper bound on the cap (Evidence).
  Settled, for a cap
  below 100%, by a BOLTs proposal for a TLV on `splice_init` and
  `splice_ack` carrying each side's cap for the new funding, so that any
  two nodes agree on it.
- **`min_lifetime` across a splice.** blips#65 does not say whether a splice
  renews the channel's `min_lifetime` for the whole balance or only for what
  it adds. tnull's review asks the same (Evidence). The wallet depends on
  neither. Settled by blips#65's text.
- **The liquidity-fee limit on a BOLT12 receive.** LDK Node builds a BOLT12
  invoice in the background and chooses its quote itself, holding it to the
  amount and the node's configured total (Evidence). The wallet sets no
  total by default, so a BOLT12 receive could pay the LSP up to its whole
  amount. The wallet makes no offers yet. Settled before it does, by a
  proportional cap in LDK Node beside the total, as jkczyz proposed in
  ldk-node#999.
- **A limit on what the wallet's own close pays.** Holding the close back
  over the on-chain fee-rate limit would leave the balance in the channel,
  so the limit should cap the rate and the close go out at it. Settled by an
  LDK Node setting that caps the rate of the close and its claims, and by
  whether a claimed payment about to expire may cost more than the limit.
- **A close with too few coins for LDK's target rate.** LDK broadcasts
  nothing, though the coins might pay a rate that confirms. Settled by a
  rust-lightning change that pays the highest rate the coins allow, less what
  a claimed payment's own claim will need.
- **Raising the fee of a close with one coin.** Once the wallet has synced
  the close's child, the coin the child spends is no longer offered, so a
  wallet with no other confirmed coin cannot raise the fee or send the close
  again (Evidence, an inference). Settled by an LDK Node change that offers a
  pending child's own coin to its replacement, for the close and its claims
  alike.
- **A close from a stale store.** Nothing holds back a close queued from a
  rolled-back or restored store once the wallet has coins (Failure Modes).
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
- **Refusing a channel that is not zero-fee.** LDK Node accepts the LSP's
  channel whatever its type (Evidence), so a channel with a commitment
  feerate would bring back the disagreement this spec rejects. Settled by an
  LDK Node hook that refuses an inbound channel by type, or a check once the
  channel exists and what the wallet does on a mismatch.
- **Leaving the forks.** The wallet runs the fork's LDK Node `a68c67c` on
  rust-lightning `b050555cf` and the LSP its `8902f23` on rust-lightning
  `8653ce2e1` (both on branch `wallet-0.3`), through LDK Server `3c4a656`. The
  wallet also takes esplora-client and bdk_esplora from forks (Evidence).
  Settled when the upstream projects take the following: upstream
  rust-lightning takes `ChannelManager::has_pending_inbound_payment`,
  `InboundHTLCStateDetails::AwaitingCommitmentToRemoveFulfill` at variant 253,
  the commitment and HTLC claim broadcast tag fixes, PR #5181's sweeper
  commits with the fork's fee bump of a batch that holds an uneconomic input,
  the in-flight cap that follows splices (with
  `outbound_max_htlc_value_in_flight_msat` at odd TLV `1_000_001`) and the
  splice-in and LSPS2 commits (including per-attempt `user_splice_id`,
  `cancel_funding_contributed_for`, `InterceptedHTLCFailureReason`,
  `pending_reestablish_forwards` at odd TLV `1_000_001`,
  `OutboundHTLCStateDetails::AwaitingCommitmentToRemoveSuccess` at variant
  253, `OutboundJITChannelState::PendingSplice` at tag 253, and
  `settled_fee_payment_htlcs` at odd TLV `1_000_001`). Upstream LDK Node takes
  `ldk-node#1231`, `PaymentReceiveFailed`, `Event::SpliceDiscarded` (variant
  249, `FundingTxCandidate.user_splice_id` at fork TLV `1_000_001`),
  `Node::splice_in_with_inputs`, `Node::splice_request_pending`, the splice
  min-depth knobs, the LSPS2 splice-in service with its planner by the
  advertised cap, and `set_gossip_source_rgs_with_timeout`, `sync_rgs`,
  `RouteNotFound`, `lsps2_offers`, `receive_via_jit_channel_with_offer` and
  `LSPS2Offer::allows_to_self_delay`, `NetworkGraph::{node_count,
  channel_count}`, `SqliteStore`'s verified WAL + `FULL` durability,
  `ldk-node#1050`'s serialized `EventQueue`, `PaymentReceived` replay
  deduplication (`StoredPaymentDetails` `emitted_claim_ids` at fork-private
  odd TLV `1_000_001`, upstream `11`, and `EventQueue::add_event_then`), its
  own splice rounds applied to the on-chain wallet at broadcast, their outputs
  unspendable until a sync reports them, the outbound send reservation with
  its attempt number and failure reason (odd TLVs `1_000_003` and
  `1_000_005`), tombstones, `Node::payment_record`, and the fail-stop
  (`NodeError::FailStopped`, `Node::fail_stop`,
  `Builder::set_fail_stop_handler`, `FailStopRecord`, and the
  `InputOwnersWrite`, `OwnedLockWrite` and `WalletFlush` operations), the
  `input_owners` record of who holds each wallet lock (`Owner` variants 252 to
  255, fields at fork TLVs `1_000_002` up), its rebuild from the locks when
  lost, the failed build when it cannot be read and
  `Node::input_owners_report`, `Node::splice_out_rounds` with the ids in the
  splice watch (fork TLV `1_000_001`), the status change event when a
  competing spend settles, the cancel of a splice-out that cannot be followed,
  `InsufficientFunds` from a maximum splice-out, no splice watch lock across a
  store write, the concurrent lookups for a claimable payment, `VssStore`'s
  lazy removals run one at a time, `SqliteStore`'s run in one transaction, a
  failed splice reported once it is saved, one request per splice-out round,
  signed only for the request on record, `Node::inbound_payment_by_hash` and
  its pre-`claim_funds` barrier, `Node::inbound_payments_by_hash` and
  `InboundPaymentBatchItem`, `Error::CorruptPaymentRecord` on
  `Node::payment_record` and `Node::inbound_payment_by_hash`,
  `Event::ChannelClosed`'s `last_local_balance_msat` and
  `channel_funding_txo`, `OnchainSyncedTx::payment_id`,
  `OnchainPayment::tx_wallet_delta`, sweeper prevouts in the wallet graph,
  `Bolt11Payment::{estimate_routing_fee, estimate_routing_fee_using_amount}`,
  `OnchainPayment::{list_unspent, tx_status, max_send_amount,
  best_block_height, prepare_send_to_address, prepare_send_all_to_address,
  prepare_bump_fee_rbf, prepared_onchain_tx, broadcast_prepared_onchain_tx}`,
  `DirectBumpOutcome`, `PreparedBroadcastOutcome`,
  `Node::bump_splice_out_fee`, `SpliceBumpOutcome`, `bump_fee_rbf`'s
  `CreateTxError::CoinSelection` to `InsufficientFunds` fix, the
  `prepared_onchain_txs` KV namespace (fork TLVs `1_000_002` up and kind
  variants `253` to `255`) with `FailStopOperation::{PreparedOnchainTxWrite,
  PreparedOnchainTxPersist}`, `UnspentOutput::is_internal`,
  `Event::OnchainWalletSynced` (`txs` at odd TLV 5), broadcast-time
  `self_role` provenance facts, and `min_confirmations` on direct sends, and
  `EsploraSyncConfig`'s response limits and raw walk, once esplora-client and
  bdk_esplora take theirs. Upstream LDK Server pins a revision with all of it
  and reads those settings. Either end's move needs its event queue drained
  first (variants 249, 251, 253 and 255) and no in-flight splices or pending
  reestablish forwards serialized under fork-only TLV types. A revision that
  numbers `Owner` otherwise, as upstream will, cannot decode a store's
  `input_owners` key, since `Owner` is not upgradable. If it rebuilds a lost
  record as this one does, it starts, keeps every lock and holds each for a
  reason unknown (spec 03, Failure Modes), so the key needs no migration
  first. One without the rebuild needs the key migrated. rust-lightning's
  `compact-graph` (`c541875f2`) is carried for an embedder, not for the
  wallet. Whether it goes upstream is the embedder's call, and the wallet can
  leave the forks without it by dropping `tender-node`'s `compact-graph`.
- **Recovery from the seed alone.** Channel state cannot be rebuilt from the
  seed. Which backup the wallet keeps (LDK peer storage with the LSP, a
  static channel backup, or a copy of the state elsewhere), and what a user
  with only the seed recovers, needs its own spec.
- **A quote the LSP cannot fund.** The LSP's quote allows any amount up
  to its configured maximum whatever coins it holds (Evidence), so a
  receive can get an invoice whose payment is failed back. Settled by an
  LDK Node service that quotes at most what its spendable coins fund
  after over-provisioning, the anchor reserve and the funding fee. Its
  costs: two buys within one quote's `valid_until` can still overcommit,
  and any peer allowed to ask learns roughly the LSP's spendable balance.
- **Micropayments.** The LSP sets `min_payment_size_msat` at what an open or
  a splice can pay for, and a receive that needs inbound cannot buy it below
  that (bLIP-52 §2). A trust-minimized backend for small amounts, Spark or Ark, could
  take those, as orange-sdk does with Spark. Settled by its own spec, under
  this spec's rule that the LSP is the wallet's only counterparty, or by
  changing that rule.
- **The notification delivery service.** Who runs it, and what it and the
  mobile OS's push service learn: the LSP's node ID and when payments arrive,
  at least. bLIP-55 asks for push payloads encrypted to the client, and
  warns that an open-source client's webhook URL scheme is public, so the URL
  must be one only the client could have made (a client signature over the
  LSP node ID, or a random 256-bit token). Settled by the mobile surface's
  spec.
- **How long the LSP holds an incoming payment for a waking wallet.** Long
  enough for a phone to wake and connect, short enough not to hold up the
  payer. LDK Node's open LSPS5 PR holds it up to 10 seconds. Settled by
  measuring wake-to-connect on the target phones.
- **Trust settings.** Which rows of "What the defaults trust" a user can move
  toward less trust, and whether a surface's defaults differ. Inference: an
  always-on daemon can afford gossip from peers and a chain source of its
  own, where a phone cannot. Settled per row, by the spec that owns it,
  when a surface asks.
- **Trampoline.** Phoenix routes through its LSP and needs no gossip. Whether
  LDK's trampoline support would let the wallet skip RGS is unchecked.
- **Mainnet.** It is not one of the wallet's networks (Boundaries). What
  must hold first includes a copy of the channel state (spec 02, Open
  Questions). Settled by adding it to the networks once that holds.
