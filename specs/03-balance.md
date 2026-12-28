# Spec 03: Balance, on-chain receive and send

## Motivation

Spec 00 promises one balance: on-chain funds the wallet receives are spliced
into its one channel with the LSP, and on-chain sends are spliced out of it.
This spec describes that mechanism. It covers when the wallet splices, at what
fee rate, what the user sees while a splice confirms, and what happens when
one fails.

A splice is not an ordinary on-chain transaction. The channel has room for one
splice the wallet takes part in at a time, and the LSP does not serve any
LSPS2 buy while one is unlocked (Evidence). A slow splice therefore holds up
receives that need new inbound capacity and every further splice. That is why
the fee rate, fee bumping and confirmation depths below matter more here than
in an ordinary on-chain wallet.

**Rejected: an on-chain balance beside the Lightning one.** That is two
balances, which spec 00 rules out. On-chain coins are shown as pending,
never as a second number the user can spend.

**Rejected: a splice-in the user starts.** The user would be managing the
channel. The wallet splices in every confirmed coin itself, and no surface
has a command for it.

**Rejected: checking for new coins on a timer.** That is a poll for
something LDK Node knows the moment its on-chain sync applies. The wallet's
LDK Node fork raises an event instead (Evidence), and the patch is offered
upstream.

**Rejected: splicing in unconfirmed coins.** LDK Node funds splices from
confirmed coins only (Evidence). If the sender replaces an unconfirmed parent,
a splice that spends it becomes invalid after it is signed. That leaves the
channel's splice slot holding a funding that can never confirm (inference).
The most it would save is one block.

**Rejected: opening a channel from the wallet when it has none.** The LSP
treats a channel the wallet opens as a routing channel, not an LSPS2 client
channel:
- the LSP keys its splice depths by an LSPS2 buy, so the wallet's channel
  would get LDK's defaults, and every later buy on it would fail;
- it holds a reserve against the wallet;
- it keeps an anchor reserve of its own for the channel.

(Evidence.) Instead, the wallet holds its coins until its first Lightning
receive opens the channel, then splices them in.

**Rejected: close, then sweep, to send the whole balance.** rust-lightning
implements only the legacy cooperative close, in which the funder, the LSP,
pays the closing fee (Evidence). The LSP would pick its rate, and no limit of
the wallet's would apply. The LSP's side of the channel would also go back on
chain, so the next receive would need a new channel, a new opening fee and
another zero-conf open. Splicing out the maximum costs one transaction at the
user's fee rate and keeps the channel's inbound capacity for the next receive.
Closing the channel to leave the LSP is a separate act, outside this spec.

**Rejected: splicing out at zero confirmations.** The LSP would lock the
splice before it confirms, at a fee rate the wallet chose. The splice is a
version-2 transaction and the commitment is TRUC, so the LSP could not get a
commitment confirmed until the splice did. It also does not own an output of a
pure splice-out that it could bump (Evidence). Its in-flight HTLCs would then
depend on a fee rate the client picked. With the LSP's depth at one block, the
wait this would save is one confirmation (Open Questions).

**Rejected: a contribution joining the peer's splice.** LDK merges a queued
contribution into the peer's splice when it is the acceptor. It aborts the
peer's splice when that splice's fee rate is over the queued contribution's
maximum (Evidence). Either way, one side's splice is held to the other side's
depth or fee rate. An LSPS2 buy that should lock at zero confirmations would
wait for the LSP's depth, or a deposit would cancel a buy. The fix belongs in
rust-lightning, where a contribution must go only into a splice its owner
initiates.

## Behavior

### Addresses and deposits

- `POST /addresses` returns a new address of the node's on-chain wallet. An
  address is never reused for a later request.
- A deposit is money paid to the wallet from outside. It is an output on the
  wallet's external keychain of a transaction that meets all of these: the
  wallet did not build it (so it is not send change), it does not spend any
  channel funding output the wallet was party to (so it is not a close
  payout), and it is neither an LDK claim nor an LDK sweep. Any unconfirmed
  output of the on-chain wallet (a deposit, send change, a close payout, a
  claim or a sweep) is pending in the balance from the moment the node sees
  it. It is never spendable, and it splices in once confirmed.
- The wallet splices in its confirmed coins that it has not reserved, all
  of them in one splice, with no change output, when all of these hold:
  - its channel with the LSP is usable;
  - no splice the wallet contributes to is being negotiated or waiting to
    lock;
  - no bought invoice holds the coins back (Receives and the splice slot);
  - the fee rate resolved for it (Fee rate, below) is within the limit;
  - the splice's fee is at most the splice-in fee share of the coins;
  - what the splice adds to the channel is at least LDK Node's 546 sat dust
    limit (Evidence).

  A coin worth at most its own input fee at that rate is left out, and decided
  on again as the rate changes. What the splice adds to the channel is the
  coins less the fee. Before LDK locks the coins or commits the contribution,
  it verifies the built contribution against the wallet's expected coin total,
  maximum fee and fee rate. On a mismatch it locks nothing and refuses, and
  the wallet removes its pre-LDK record, raises `splice_in_failed` with
  `contribution_mismatch` once, keeps the event loop running, and waits for
  the next trigger rather than retrying in a loop (Failure Modes).
- The splice-in fee share defaults to 30%, the relative limit lightning-kmp,
  the library behind Phoenix, applies to its own splice-ins (Evidence). The
  daemon's `--max-splice-in-fee-percent` overrides it with a whole percent. It
  floats with the fee rate. A single-coin splice-in is about 218 vB
  (Evidence), so at 2 sat/vB coins worth about 1,500 sat go in. Every
  splice-in holds the channel's splice slot until it locks, refusing receives
  that need new inbound meanwhile, so without the share anyone who knows an
  address could keep them refused for the price of a dust coin a block. With
  it, each such splice costs them more than three times its fee, paid to the
  wallet.
- The wallet decides this again, as a pure function of the channel's state,
  its coins, the estimate and the limit, at each of these:
  - at start;
  - on each on-chain sync that changes the wallet's transactions or its chain
    tip;
  - when the channel becomes usable;
  - when a splice the wallet contributed to locks or fails;
  - when a payment is received, once its invoice is recorded as paid.

  Re-deciding on each block covers coins held over the limit as fee
  estimates fall.
- A deposit that arrives while the wallet has no channel waits. The first
  Lightning receive opens the channel (spec 00, Liquidity), and the deposit is
  spliced in once that channel is usable.
- The coins are spendable in the channel once both ends have sent
  `splice_locked`. The wallet locks a splice it contributes to after one
  confirmation. The LSP locks one at its own configured depth. The wallet
  cannot learn that depth, because `splice_init` and `splice_ack` do not carry
  a depth (Evidence).

### Sends on chain

- `POST /onchain-payments` sends to a Bitcoin address of the wallet's
  network. It names an amount or `all`, and optionally a fee rate. Its `id`
  is chosen by the client, so a retried request pays once.
- With a usable channel, a send is a splice-out from the channel. The amount
  goes to the address, and the fee comes out of the channel balance on top.
  `all` splices out the most the channel allows at that fee rate. With no
  reserve held against the wallet, that is the whole balance less the fee,
  bounded by LDK's minimum channel value and by keeping a commitment output
  (Evidence). The channel stays open.
- With no channel and no unresolved closed channel, a send spends the
  wallet's confirmed, unlocked on-chain coins directly (at least one
  confirmation), and `all` spends every confirmed, unlocked coin (leaving
  locked and unconfirmed coins out).
- With a channel, a send never spends on-chain coins. Coins not yet spliced in
  stay pending and splice in as above. One narrow exception applies to an
  already-signed unconfirmed direct send. If a channel opens before it
  confirms, bumping that direct send still spends on-chain coins to replace it
  while retaining the channel's anchor reserve.
- The wallet refuses a send when:
  - a splice the wallet contributes to is unlocked (`409`, with that splice's
    `txid` once signed and its confirmations). That holds for the retry of a
    failed send too. It stops holding once the channel closes, so it is not
    what makes a retry safe. The rule for a failed send below is what makes it
    safe;
  - the amount is over the most the wallet can send at that fee rate (`422`,
    with that maximum), or for `all` the wallet cannot cover a dust-sized
    output and its fee at that rate (`422`);
  - the resolved fee rate is over the limit (`422`, with the estimate and the
    limit);
  - a named rate is below 1 sat/vB, or below the estimate without
    `below_estimate` (`422`, with the estimate);
  - the address is not of the wallet's network, or the amount is not a whole
    number of satoshis (`422`);
  - the channel is offline, opening or closing, with no channel listed, a
    closed channel is unresolved (`lightning_balances` non-empty), the node
    has fail-stopped, or a buy or the start of another splice keeps the splice
    slot (`503`; Receives and the splice slot).

  The wallet looks up the send's `id` before any of these checks except the
  network check, so repeating the request of a send that may still pay, or
  has, is `409` (below) whatever the channel does. After that, a request under
  another `id` (including a retry of a failed send) with the same address and
  amount as an earlier open send that may still confirm (`negotiating`,
  `confirming`, or `conflicted` while still open) is refused with `409` and
  the earlier send's path in `Location`, unless `send_anyway` is true, so a
  client that lost an earlier response and retries under a new `id` does not
  pay twice.
- A send is in one of five states:
  - `negotiating`: being negotiated with the LSP, or waiting for a round that
    nothing shows was sent and nothing rules out;
  - `confirming`: a transaction of it is signed and may have been broadcast,
    unconfirmed;
  - `confirmed`: its transaction has at least one confirmation;
  - `conflicted`: every signed version was invalidated by a confirmed
    conflicting transaction (such as the channel closing on the old funding,
    or another spend of a direct send's inputs);
  - `failed`: it ended with no signed version on record, and no round of it
    can confirm any more, with why.

  A send that was bumped is confirmed by whichever of its transactions
  confirms, and its `txid` becomes that one's. A reorg can take a
  `confirmed` or `conflicted` send back to `confirming`.
- A `POST` whose `id` is a failed send with the same request tries it again,
  but only if, for every `user_splice_id` on the send's record, LDK has no
  splice pending and LDK Node has no round that may still confirm. Otherwise
  it is `409`. A failure LDK reports is not proof that nothing was signed
  (Records and restarts). One whose `id` is a send in any other state
  (`conflicted` included, so a reorg cannot turn a retry into a second
  payment), or a send with a different request, is `409`, with the send's path
  in `Location`.
- `POST /onchain-payments/{id}/bump` replaces a `confirming` send's
  transaction at the fee rate it gives and returns `200 OK` with the
  `OnchainPayment`:
  - a splice-out by channel-only RBF of the splice (never spending on-chain
    coins). The response returns the pre-bump payment while the replacement
    negotiates. The replacement transaction or failure arrives on `/events`
    (`onchain_payment_confirming` with the new `txid`, or
    `onchain_payment_bump_failed`);
  - a direct send by RBF of the transaction without shrinking recipient
    outputs, persisting the prepared replacement before best-effort broadcast
    and returning the updated payment (or the refreshed state if broadcast was
    skipped because the send already resolved).

  The rate must be one the replacement can carry. It must be above the
  transaction's own rate and enough for the replacement rules (Evidence).
  Anything less is `422` (`/problems/bump-fee-rate-too-low`, with
  `fee_rate_sat_per_vb` and `min_fee_rate_sat_per_vb`). Insufficient channel
  or on-chain funds is `422` (`/problems/bump-insufficient-funds`, with
  `fee_rate_sat_per_vb`). A bump names its rate, so no limit applies to it. An
  `id` with no send (or invalid hex) is `404`. A rate of `0` is `422`
  (`/problems/fee-rate-too-low`). A send not `confirming` is `409`
  (`/problems/onchain-payment-not-confirming`). One that cannot be bumped is
  `409` (`/problems/onchain-payment-not-bumpable`). A channel with an active
  splice or bump is `409` (`/problems/onchain-payment-bump-in-progress`). A
  direct bump while a closed channel has unresolved funds is `503`
  (`/problems/channel-unusable`). A node refusal is `503`
  (`/problems/bump-refused`).

### Fee rate

- Two numbers set an on-chain fee: the rate the wallet bids, and the limit
  on that bid when the wallet chooses it.
- The wallet bids LDK's funding-fee estimate, which targets confirmation
  within 12 blocks (Evidence). A send may name its own rate instead.
- A rate the send names is used as given, with no limit check, as long as it
  is at least 1 sat/vB. LDK carries a splice's rate in 32 bits of sat/kWu
  (Evidence), so at a higher one, from 17,179,870 sat/vB, the most a send can
  pay is zero. One below the estimate is `422`, naming the estimate, unless
  the request also sets `below_estimate`. Such a send can hold the channel's
  splice slot, and with it receives that need new inbound, until it confirms.
- A rate the wallet chooses is checked against the limit:
  - a send over the limit is refused, naming the estimate and the limit;
  - a splice-in over the limit is held and reported, naming both, and
    decided again on the next trigger.
- The limit defaults to 25 sat/vB, and the daemon's
  `--max-onchain-fee-rate-sat-per-vb` overrides it (spec 00, Fee limits). In
  the year to 2026-12-04 the blocks' median fee rate, averaged over each
  eight-hour window, never passed 7 sat/vB. Over three years, averaged over
  twelve-hour windows, it was above 25 sat/vB in about one window in nine. All
  of those windows were fee spikes (Evidence). A splice-in held by the limit
  only waits, and at 25 sat/vB a single-coin splice-in costs about 5,500 sat.
  The limit is also the splice-in's absolute bound, in place of
  lightning-kmp's 2,000 sat cap.
- A rate on a surface is whole sat/vB. The core holds it as sat/kWu
  (1 sat/vB = 250 sat/kWu), and raises it to LDK's floor of 253 sat/kWu
  (Evidence). When displayed on a surface, a rate the user named and the
  limit show exactly as given (a named 1 sat/vB stays 1 even though the
  core raised it to 253 sat/kWu), while an estimate converted from sat/kWu
  rounds up (`ceil`), so a shown estimate is never below what would be paid
  and `fee_over_limit` always shows the estimate above the limit.
- The maximum rate LDK may accept in negotiation is the bid itself. The
  wallet's contribution does not join any other splice, so nothing should
  raise the rate.
- A send bid below the estimate keeps the channel's splice slot busy until
  it confirms and locks. The send's resource carries the rate and the
  estimate it was made against, so a surface can say so before the user
  waits.

### Zero confirmations and fee bumping

- The wallet's splice depths:
  - inbound 0: the LSP's own splices, buys included, lock at once, as
    spec 00 asks;
  - outbound 1: a splice the wallet contributes to locks at one
    confirmation.
- The LSP's depths:
  - outbound 0;
  - inbound 1. An operator may set more, at the wallet's cost. Until the
    wallet's splice locks, receives that need new inbound and sends on chain
    are refused, so each further block lengthens that refusal after every
    deposit and every send. LDK's default of 6 (spec 00, Evidence) makes it
    about an hour each time.
- A splice can be fee-bumped by RBF until a `splice_locked` has been sent
  for it, if its own effective depth is above zero at both ends. A splice
  the wallet contributes to therefore can be bumped. An LSPS2 buy splice,
  locked at zero, cannot.
- Bumping rests on rust-lightning taking per-splice RBF (Boundaries; Open
  Questions, "RBF on a zero-conf channel, upstream"). If it cannot, no splice
  on the channel can be bumped. The wallet then has no `bump`, and every
  splice bids at least the estimate. A named rate may only raise the bid, and
  `below_estimate` is refused.
- Neither side's queued contribution joins the other's splice, or aborts it.
  It is initiated by its owner once the channel is free.
- If both sides send `stfu` at once, BOLT 2 makes the funder, the LSP, the
  initiator (Evidence). The LSP's splice goes first, and the wallet's
  contribution waits for it.

### Receives and the splice slot

A receive that needs new inbound capacity and a splice of the wallet's want
the same slot. The LSP sells the receive's invoice either way, but while
the wallet's splice is unlocked it can only hold the payment, usually until
the payment is too close to expiry to deliver (Evidence). So whichever began
first goes first, and a bought invoice counts as begun until it is paid or
expires.

- While a splice the wallet contributes to is unlocked, a receive that needs
  new inbound capacity is refused before any invoice or buy exists. The
  refusal is `409`, naming the splice's `txid` once signed and its
  confirmations so far. It does not name a number of blocks to wait, since the
  wallet cannot learn the LSP's depth. With several rounds, it names the
  confirmed one, else the last signed.
- That refusal reads LDK's pending splices alone. A splice only the LSP funds
  does not cause a refusal, because the LSP serves its own buys in turn.
- No splice-in starts while an invoice the wallet bought capacity for is
  unpaid and unexpired. This applies after every rule in Addresses and
  deposits. It holds back only a splice-in that would otherwise start, and the
  coins show as `waiting`.
- That wait ends once the newest coin the splice-in would include has 6
  confirmations, or one block later. The confirmations are counted from LDK's
  best block, which can trail the on-chain wallet's as a block arrives. That
  is about the default invoice expiry. Without an end, whoever can make a shop
  issue invoices could keep its deposits out of the channel. After it, a
  splice-in may start under a bought invoice, whose payment is then held as
  above.
- A buy, the start of a splice-in and that of a send never overlap. A
  receive's check, buy and record exclude the start of a splice, and a start
  decides again, reading the channel and the bought invoices, once it
  excludes buys. A splice-in's start that finds a buy or a send's start under
  way takes its turn when those in flight end, and the event loop never waits
  for them. A receive waits up to 10 s for a start, or for the buys one is
  queued behind, and is then refused with
  `503`. One whose caller goes away while it waits buys nothing.
- A send's start excludes the others from its first check until LDK's answer
  is on record. No other splice of the wallet's can start in between, so the
  unlocked splice it looks for is still the whole answer when it asks LDK. It
  waits up to 10 s for its turn, and for another request that holds its `id`,
  together. Then it is refused with `503`, or with `409` if its `id` already
  names a send that is in its way. If the `id`'s record is still in use, by
  another request, a read or an event, the `503` says that the send's state is
  not known. One whose caller goes away while it waits for its turn sends
  nothing.
- A receive within the channel's existing inbound capacity is unaffected. So
  are Lightning sends, because LDK bounds them by the smaller of the old and
  new funding (spec 00, Evidence).

### The balance

- `spendable_msat` is the channel's outbound capacity, as before. During a
  splice-out, LDK already holds it to the smaller of the old and new funding.
  Open-channel `spendable_msat` and `incoming_payment` are both read from the
  same `ChannelDetails` snapshot (`ChannelManager`), never split across
  `ChannelManager` and `ChainMonitor`, so once an inbound HTLC is committed by
  the peer it is in exactly one of `spendable_msat` or `pending_msat` at every
  instant. It is in neither before the peer's `commitment_signed`
  (`RemoteAnnounced`, omitted from `pending_inbound_htlcs`), because nothing
  is owed yet. It is in `incoming_payment` from the peer's `commitment_signed`
  (`AwaitingRemoteRevokeToAdd`), while `Committed`, and while queued in the
  holding cell (`AwaitingCommitmentToRemoveFulfill`). It moves atomically into
  `spendable_msat` once `claim_funds` marks it `LocalRemoved(Fulfill)`
  (`AwaitingRemoteRevokeToRemoveFulfill`), even while deferred monitor
  persistence or remote revocation is still in flight. It is in neither when
  failing back (`AwaitingRemoteRevokeToRemoveFail`). What `ChainMonitor`
  reports for an open channel (`list_balances`) is the same funds again, so it
  is left out.
- A closed channel's funds move from its monitor to LDK's sweeper to the
  on-chain wallet, and no one call reads all three. The wallet prefers
  missing funds for one read to counting them twice:
  - It reads the channels, which sweeps the on-chain wallet has confirmed, the
    on-chain coins, the monitors, the sweeper, the best block and the channels
    again, in that order. A splice-in that starts in between locks its coins,
    then appears on its channel, so coins read before the channels would be
    counted as coins and again as a splice-in. Coins that reach the on-chain
    wallet after it is read are missed. A sweep whose confirmation were read
    after the coins could be taken as counted without being among them.
  - An output can be in both the monitor and the sweeper, either because it
    moves between their reads or because a crash follows its release. LDK
    persists the two and the best block apart, so a restart can load a monitor
    and a best block from before the release beside a sweeper from after it.
    The monitor's entry is therefore not counted while the sweeper lists
    anything of the same channel, or once the best block is at the height that
    releases it.
  - If a channel was listed in only one of the two reads, or its closing or
    its funding differs between them, all of it is read again, up to three
    times in all. A channel that still changed is left out of both numbers,
    and `uncounted` is set.
  - It counts only what nothing else can hold too (`closing`, below), and
    sets `uncounted` for the rest.
- One Lightning payment carries no more than the channel's in-flight cap: the
  LSP's advertised cap, which at 100% is `u64::MAX`, capped at each funding's
  value, so it rises with a splice-in and falls with a splice-out (spec 00,
  Constraints). The cap bounds the HTLC the wallet offers the LSP. That HTLC
  carries the amount and every routing fee on the route, and LDK's router
  takes the limit LDK reports for the next HTLC as the first hop's liquidity,
  so it never routes over the cap (Evidence). That limit is the lower of what
  the HTLCs already in flight leave of the cap and of the wallet's balance, so
  other sends pending lower it.
  - A Lightning send whose amount alone is over that limit is refused before
    it is tried (`422`, `/problems/amount-over-limit`, with the limit in
    `limit_msat`). No route can carry it, in one part or several, since every
    part leaves over a usable channel (Evidence). The limit is the sum of
    those channels' limits, as LDK can split a payment over them. It is read
    once, after the send's waits. One that rises after the read costs a
    refusal that records nothing, and one that falls leaves the node to refuse
    the send. Before the refusal the store is read again, as the send that
    lowered the limit may be this one's twin, and a repeated send is answered
    with the first (`409`, spec 01).
  - One whose amount is within it, but whose amount plus routing-fee limit is
    not, is sent. If the node finds no route for it as it begins (`422`
    `/problems/send-refused`, spec 01), the refusal names that limit, read
    again after it, in `limit_msat` beside the routing-fee limit in
    `max_routing_fee_msat`, since either may be why. LDK says that no route
    fit but does not say which limit caused that (spec 00, Evidence). With no
    snapshot of the network the refusal is `503` instead (spec 00, Routing),
    as a retry may get one. A later attempt's failure carries LDK's reason
    only.
- `pending_msat` is the sum of `pending`, a list of parts, each with
  `amount_msat` and a `reason`. A part is funds that are neither spendable
  nor resolved, and no guarantee that they arrive:
  - `below_dust`: confirmed coins whose splice-in would add less than LDK
    Node's dust limit after fees, with what it would add and the limit;
  - `below_fee`: confirmed coins each worth at most its own input fee at
    the resolved rate, with the rate;
  - `closing`: a closed channel's funds, one part per channel, before the
    fee of the sweep that brings them to the on-chain wallet, with its
    `channel_id` and `unlock_height`, the block at which LDK releases the
    last of them, null once it has. It holds outputs LDK has released to its
    sweeper and the sweeper has not yet spent, and the wallet's own output of
    its own confirmed commitment while the `to_self_delay` runs. Only the
    second has an `unlock_height`, so it takes a close of the wallet's own
    (Failure Modes);
  - `fee_over_limit`: confirmed coins held because the estimate is over the
    limit, with both;
  - `fee_over_share`: confirmed coins whose splice fee is over the
    splice-in fee share, with the fee and the share;
  - `incoming_payment`: an HTLC to the wallet not yet claimed;
  - `no_channel`: confirmed coins waiting for a usable channel;
  - `outgoing`: a stuck send (below), what its payments in flight on an open
    channel hold, routing fees included, with its `payment_hash` and
    `timeout_height`, the last block at which one of them expires. The send
    can time out only after that block, and may still succeed. A payment too
    small for an output of its own on the commitment has the height too,
    though nothing on chain could time it out;
  - `splicing`: what a splice-in adds, from its negotiation until it locks,
    with its `txid` once signed and its confirmations;
  - `unconfirmed`: an unconfirmed output of the on-chain wallet, with its
    `txid`;
  - `waiting`: confirmed coins waiting for the next splice-in to start,
    while another splice of the wallet's is unlocked, or while a bought
    invoice holds them back.

  A send in flight is in neither number. It has left `spendable_msat`, and
  within seconds it is the payee's or is back. One still in flight after the
  stuck-send threshold is shown as `outgoing`, wherever it waits, whether with
  a node on the route or in the wallet's own channel for the LSP to answer.
  The threshold is 60 s unless `--stuck-send-after-secs` says otherwise. LDK
  starts no new attempt after 10 s (Evidence), so a send that old has nothing
  left to wait for but an answer. It is a display choice and changes nothing
  about the send. The wallet keeps the time it handed a send to LDK Node in
  memory only, so a send still in flight after a restart is `outgoing` at
  once, and time the host spends suspended may not count towards the
  threshold. A send LDK Node records as succeeded is the payee's in full, even
  while part of it is still in flight.

  A deposit's confirmed coins can appear in two parts when some are worth at
  most their input fee (`below_fee`) and the rest are held or waiting.
- `uncounted` is true when some of the wallet's funds may be in neither
  number:
  - a channel that is listed as closing, in any state: LDK can hold the
    wallet's signature of a close, forget it on a disconnect, and list the
    channel on while the LSP broadcasts that close (Evidence);
  - anything else LDK reports for a closed channel: a close or the LSP's
    commitment not yet six blocks deep, a payment that was on the channel, an
    output of the wallet's that the monitor lists at or past its
    `unlock_height` or while the sweeper lists anything of the same channel,
    a sweep whose transaction is built, until the on-chain wallet has that
    transaction confirmed, and one not built whose channel is unknown. The
    on-chain wallet may already list the same coins. A transaction of the
    LSP's that spends the output instead pays the wallet nothing, so the
    on-chain wallet never has it, and the flag stays until LDK stops tracking
    the output (Failure Modes);
  - a channel that changed across every read;
  - a send in flight on an open channel whose record says it failed, is
    missing or cannot be read, or that LDK reports in a state it does not
    name;
  - a splice-in whose record is missing or cannot be decoded, or any
    undecodable splice-in record (Failure Modes);
  - locked on-chain coins with no live splice-in candidate and no
    `negotiating` record (for example, coins locked before
    `funding_contributed` whose record is absent, or coins awaiting
    `DiscardFunding` release), or locked unconfirmed coins;
  - a coin still unspent that LDK Node holds locked for a reason it lost,
    whatever splice-in is live. It is never counted as part of a splice-in
    (Failure Modes).

  One interval of a closed channel's funds is in neither number with
  `uncounted` false: from LDK's monitor releasing an output until its sweeper
  tracks it, or, for an output that pays the on-chain wallet directly, until
  that wallet's next sync (Failure Modes).

### The activity feed

The wallet records a durable, append-and-update activity ledger in
`tender / activity` and `tender / activity_meta` (spec 04) that reconciles
against the settled balance:

```text
opening_balance + checkpoint_balance + sum(settled_entries) == settled_balance
```

where `settled_balance = spendable_msat + pending_msat`.

There are eight activity kinds, keyed by fixed-width lowercase hex identifiers:

| Prefix | Kind | Source | Net delta (`msat`) |
|---|---|---|---|
| `lr_` | Lightning receive (`PaymentId`) | `PaymentReceived` | `+amount` |
| `ls_` | Lightning send (`PaymentHash`) | `Wallet::send` (pending, never downgrades `Settled`), `PaymentSuccessful`, `PaymentFailed` | `-(amount + fee)` when `Settled` with known fee. `0` when `Pending` or `Failed`. `Unknown` while `Settled` without fee until finalized, then `0` |
| `od_` | On-chain deposit (`PaymentId`) | `OnchainWalletSynced` (`tx_type: None`, inbound). The authoritative `txid` always comes from `Node::payment_record(payment_id)`, never from `OnchainSyncedTx.txid` (a replaced transaction can emit an older txid under the same `PaymentId`) | `+amount` when `Confirmed` or `Unconfirmed` and still in `list_unspent()`. `0` when evicted or `Conflicted` |
| `os_` | On-chain send (`OnchainSendId`) | `onchain_sends` creation, signing, RBF bump, and settlement | `-(amount + fee) + returned_to_wallet` when `Confirmed`, or `Confirming` while `is_canonical`. `0` when evicted (`!is_canonical`), `Negotiating`, `Failed`, or `Conflicted`. `Unknown` while `Confirmed` without amount/fee until finalized, then `0` |
| `si_` | Splice-in (`UserSpliceId`) | `SpliceNegotiated`, `SpliceDiscarded`, `SpliceNegotiationFailed`, `ChannelReady`, and `OnchainWalletSynced` (persisted before `tender / splice_ins` removes the record) | `-fee` when `Unconfirmed` or `Confirmed`. `0` when `Conflicted` or `Failed` |
| `ab_` | Anchor bump (`Txid`) | `OnchainWalletSynced` (`TransactionType::AnchorBump`) | `-fee` when `Confirmed`, or `Unconfirmed` and `is_canonical`. `0` when evicted or `Conflicted`. The fee is `None` if `sent_sats < received_sats` |
| `cc_` | Channel close (`ChannelId`) | `ChannelClosed` plus confirmed `CooperativeClose`, `UnilateralClose`, `Claim`, and `Sweep` transactions tracked in `tender / activity_meta / close_txs_<channel_id_hex>` | `0` while `Closing`. Once `Settled`, `claimed - channel_balance` for cooperative closes that carry `channel_balance`, `-fee` when `channel_balance` is absent and fee is known, `Unknown` when both are absent until finalized, then `0` |
| `un_` | Unattributed drift (`UnattributedId`) | Settled-snapshot reconciliation | `delta` (signed) |

- **`returned_to_wallet` for self-sends.** For a direct on-chain send,
  `returned_to_wallet = (amount + fee) - (sent_sats - received_sats)` when the
  wallet's net outflow is less than `amount + fee`. For a splice-out (whose
  BDK `sent_sats` is `0` and whose transaction type is `InteractiveFunding`),
  `returned_to_wallet = received_sats * 1000`. Both direct self-sends and
  self splice-outs yield net delta `-fee`.
- **Cooperative closes versus force closes.** `channel_balance` is captured
  from `last_local_balance_msat` only for cooperative closes
  (`LocallyInitiatedCooperativeClosure` and
  `CounterpartyInitiatedCooperativeClosure`), because `rust-lightning`
  requires no pending splice, no pending inbound HTLCs, no pending outbound
  HTLCs, and no pending fee update before cooperative closing negotiation
  starts (Evidence). Cooperative closes record `fee = 0` for LSP-funded
  channels and expose `close_loss = channel_balance - claimed - fee`. Every
  force close (`LocalForce`, `RemoteForce`, `Revoked`, `Other`) leaves
  `channel_balance` absent so settled reconciliation books the exact net loss
  without a spurious `close_loss` offset.
- **Multi-channel batch sweeps and late sweeps.** When a confirmed `Sweep`
  transaction spends outputs from multiple channels, input amounts from
  `PendingSweepBalance` split `fee_sats` pro rata using largest-remainder
  rounding. Only confirmed `CooperativeClose`, `UnilateralClose`, `Claim`, and
  `Sweep` transactions attach to `cc_<channel_id>`. A close with
  `last_local_balance_msat == Some(0)` (or both `channel_funding_txo` and
  `last_local_balance_msat` absent) and no attached or pending balances is
  skipped. If a late confirmed sweep or claim attaches after finalization, the
  entry updates under the writer lock and adjusts the in-memory settled sum by
  the difference. If a late confirmed sweep or claim arrives for a channel
  whose `cc_` row was already folded into the checkpoint (`existing` absent
  and `checkpoint_count > 0`), no new `cc_` row is rebuilt on top of the
  checkpoint, and settled reconciliation absorbs the late sweep.
- **Finalization and read-only live joins.** Entries finalize once confirmed
  at least `6` blocks deep (`FINALIZATION_DEPTH = 6`, matching
  `ANTI_REORG_DELAY`), immediately on creation or settlement (`lr_`,
  `ls_::Settled`, and `un_`), or immediately for terminal zero-delta entries
  (failed `si_`, and non-open failed or conflicted `os_`). Failed `ls_` sends
  have zero delta and are foldable into the checkpoint, while remaining
  unfinalized so a retry can reuse the key. A `cc_` entry transitions to
  `Settled` under the same predicate that clears `uncounted` for that channel
  (no live channel entry, no `lightning_balances`, and every
  `PendingSweepBalance` confirmed), and finalizes only when either:
  - at least one attached payout transaction is present and every attached
    transaction is `>= 6` blocks deep,
  - its recorded closing transaction is `>= 6` blocks deep,
  - it is a cooperative close with `channel_balance == Some(0)` (a dust-only
    close never finalizes before its closing transaction reaches depth 6 or
    the no-payout wait below completes), or
  - it has no attached payout transactions and no BDK-tracked closing
    transaction, and `best_block_height - settled_at_height >= 6`, where
    `settled_at_height` is recorded in `close_txs_<channel_id>` when the close
    is first observed `Settled` with zero attached transactions (unblocking
    sub-dust force closes and dust-only cooperative closes that BDK drops).
  `Wallet::activity` serves directly from `tender / activity` without waiting
  for the background index scan and applies read-only live status joins only
  to unfinalized entries, never mutating KV on read.
- **Settled-snapshot gate, baseline, and unattributed drift.** Reconciliation
  runs strictly after `event_handled()` under the writer lock, only when:
  - the background index scan has completed (`index_ready`),
  - both `lightning` and `onchain` wallets have synced strictly after
    `wallet_started_at_secs`,
  - `uncounted` is `false` and no `Closing`, `IncomingPayment`, `Outgoing`,
    or `Splicing` `PendingPart` is present,
  - no pending outbound HTLCs and no `Negotiating` on-chain send exist,
  - no `Unpriced` entry and no corrupt row or corrupt checkpoint metadata are
    present, and `pending_delete` is empty.

  On the first settled snapshots with `opening_balance == None`, open on-chain
  sends, signed splice-ins, and unconfirmed inbound on-chain deposits (`od_`)
  are seeded first. Any seeding error skips the baseline capture pass (fail
  closed). Once seeding succeeds, `opening_balance` is persisted only after
  two consecutive settled sync cycles (with both Lightning and on-chain sync
  advancing) confirm the exact same candidate value, resetting on mismatch,
  with zero `un_` entries emitted. After baseline capture, a non-zero residual
  is emitted as a new `un_` entry only after two consecutive sync cycles
  confirm the exact same delta. A `Balanced` snapshot clears any pending
  candidate. At most `32` unfolded `un_` entries
  (`MAX_UNATTRIBUTED_ENTRIES = 32`) are retained, and further confirmed drift
  coalesces into the newest unfolded `un_` entry.
- **Event-hook errors, corrupt rows, and post-ack checkpointing.** Activity
  hooks run in both startup replay (`replay_queued_events`) and the live
  event loop (`on_event`) strictly before `event_handled()`. A real KV I/O
  or node-read error stops replay or the event loop before acknowledgement so
  the event replays cleanly on restart. A corrupt existing activity row,
  corrupt close-tx metadata, or corrupt checkpoint metadata is passed over
  without overwriting bytes, sets `corrupt_rows_present = true` (suspending
  `un_` reconciliation), and leaves payments running. Bounded two-phase
  pruning (`PRUNE_BATCH = 50`, `Settings::max_activity_entries` default
  `10_000`, minimum `50`) and `resume_pending_delete` run strictly after
  `event_handled()` (and `resume_pending_delete` at startup before replay).

### Events

The stream gains these events:
- `onchain_received`: a deposit (Addresses and deposits) is first seen, or
  confirms. Send change, close payouts, claims and sweeps still change
  `/balance` but do not raise `onchain_received`, so the wallet's own channel
  or send activity does not wake subscribers watching for external deposits.
- `splice_in_started`: a splice-in is negotiated and signed.
- `splice_in_held`: coins are held over the fee-rate limit or the splice-in
  fee share, with the reason and the fields its `pending` part carries. Raised
  once per hold, not once per block. A hold is its reason and the coins it
  holds (for `fee_over_share`, those worth more than their input fee). A new
  hold begins when either changes, or when the same coins are held again after
  any other decision on them, such as a moment with no usable channel or a
  splice-in that failed. A `fee_over_limit` hold holds every coin decided on,
  so a fee change that leaves the estimate over the limit begins no new hold.
  Under `fee_over_share`, a fee change that moves a coin across its input fee
  changes the held set, so it begins a new hold if the new decision is still
  `fee_over_share`. The wallet's estimate changes only when LDK Node refreshes
  it, every 600 s (Evidence), so a refresh adds at most one event. The event's
  fields are a snapshot of the part when the hold began. They are not a live
  value. A later estimate or fee shows in `/balance`, the one live number,
  which a client re-reads (spec 01, Events). The wallet keeps the last hold in
  memory only, so a hold still in place across a restart is raised again at
  the first decision after the start that holds its coins, a repeat spec 01's
  at-least-once delivery allows. That event carries a fresh snapshot of the
  part at that decision, which may differ from the one raised before the
  restart. The event reaches only a client subscribed when it is sent. The
  first decision can come before any client can subscribe (for the daemon,
  before the API serves), or a client can subscribe just after the event is
  sent. Either one reads the hold from `/balance`. A client already subscribed
  hears it, such as when the LSP reconnects late. The first decision then
  comes at the next trigger after the reconnect, such as a new block or a
  deposit, since a reconnect is not a trigger.
- `splice_in_confirmed`: a splice-in has locked, and its coins are
  spendable.
- `splice_in_failed`: a splice-in failed, with why. Its coins are decided on
  at the next trigger once they are free: at once for a round never signed,
  and for a signed round once LDK Node retires its owner, which can take 6
  blocks (Failure Modes). Beyond LDK's negotiation failure
  reasons, the wallet raises `abandoned` (a signed round LDK dropped before
  broadcast), `conflicted` (a channel close or confirmed conflict invalidated
  a signed round), `contribution_mismatch` (the built contribution did not
  match what the wallet decided, refused before locking inputs or committing
  to LDK), `interrupted` (an unsigned record orphaned across a restart), and
  `superseded` (a sibling splice round locked and superseded an unconfirmed
  round). A negotiation failure is raised once LDK has saved it, so a crash
  cannot bring the round back (Evidence).
- `onchain_payment_bump_failed`, `onchain_payment_confirming`,
  `onchain_payment_confirmed`, `onchain_payment_conflicted` and
  `onchain_payment_failed`: a send changed state, signed a replacement
  transaction, or had an async splice fee bump fail. `onchain_payment_failed`
  is raised when a send is recorded as `failed` (Records and restarts), which
  can be long after LDK reports the failure. A failed bump leaves an
  already-signed send in `confirming` and raises `onchain_payment_bump_failed`
  (carrying the failure reason) when LDK reports `SpliceNegotiationFailed`
  since start for one of the send's `bump_splices` ids that has no `Signed`
  round while the send still shows `confirming`. For signed sends, the first
  evaluation at start records each send's `(state, txid)` in memory without
  raising events, and later evaluations when a direct send or direct bump is
  signed and on `SpliceNegotiated`, `SpliceNegotiationFailed`, `ChannelReady`,
  the on-chain sync event and a splice-out's status change event compare each
  send's derived `(state, txid)` (`confirming`, `confirmed` or `conflicted`,
  with the reported version's `txid`) against the last pair seen in memory and
  raise the event for any change, including a new replacement `txid` (wallet
  or LSP bump) and a reorg back to `confirming`. Chain transitions among those
  three states missed while the daemon was down, and failures recorded during
  exclusive pre-start replay or repair (before any client can subscribe), do
  not raise an event on restart, the same as `invoice_expired` (spec 01).
  LDK-queued `SpliceNegotiated` and `SpliceNegotiationFailed` events still
  replay until handled.

Each names the resource it changed by path: `/balance`, or the send.

A deposit's `onchain_received` comes before the `splice_in_started` or
`splice_in_held` that the decision on the same sync raises. The order holds
within that one sync only. LDK Node applies a sync to the wallet before it
queues the sync's event (Evidence), so a decision on an event queued earlier
can already read the deposit and raise its `splice_in_held` or
`splice_in_started` before the deposit's `onchain_received`.

### Records and restarts

- All operations on an on-chain send (`POST /onchain-payments` and
  `POST /onchain-payments/{id}/bump`) are serialized per `id` across the
  read, request comparison, record write and LDK call, so concurrent
  requests or bumps for the same `id` cannot race a read-modify-write on
  `onchain_payments/<id>` (Evidence).
- A send takes the splice slot first and its own lock second. The event loop
  can own the slot, through a splice-in's start it queued, while it waits for
  a send's lock. So nothing waits for the slot, or for a second send's lock,
  while it holds one.
- Once it holds the slot, a send goes on whether or not its caller still
  waits, until it ends or the process does.
- An error or refusal of a send says only why this request did not start a
  payment, or that its outcome is not known. It never says anything about the
  `id` as a whole, and never that paying again under a new `id` is safe. One
  rule holds for clients: to try the same payment again, repeat it under the
  same `id`. To learn what became of it, read the `id`
  (`GET /onchain-payments/{id}`). A new `id` is a new payment. A send that
  reads `failed` is over and will not pay unless retried under the same `id`
  (LDK Node reports a failure only once LDK has persisted it, and live
  settling otherwise waits until every round is beaten 6 blocks deep). A new
  `id` can then make another request, and repeating the same `id` tries again
  unless a late `SpliceNegotiated` of a losing round has turned the send
  `conflicted`.
- The wallet records each send and each splice-in before LDK sees it:
  - its `id`;
  - LDK's `user_splice_id` for a splice (a new one for each retry of a failed
    splice-out, with those before it kept), or a caller-supplied durable
    operation ID `(id, version)` for a direct send or direct bump;
  - for a send, the complete immutable request (`address`, `amount` or `all`,
    explicit `fee_rate_sat_per_vb` if the request named one, and
    `below_estimate`) for retry-equivalence checks, plus the resolved rate
    and `estimate_sat_per_vb` the attempt was made against (returned by
    `GET /onchain-payments/{id}`, spec 01);
  - the amount the splice adds or removes, and its fee, once LDK has built
    the contribution.

  A record written before LDK's call means a crash between the two leaves a
  record LDK never saw, never the reverse.
- **Direct on-chain sends and direct RBF bumps**: upstream LDK Node's
  `send_to_address`, `send_all_to_address` and `bump_fee_rbf` broadcast the
  signed transaction before returning its `txid` to the caller (Evidence),
  which would let a crash in between look unsigned on restart and allow a
  duplicate send on retry. Instead, direct sends and direct bumps use a
  prepare-persist-broadcast flow in our LDK Node fork (Boundaries):
  1. under the per-`id` lock, Tender persists the unsigned intent (or pending
     bump) in `onchain_payments/<id>` before calling LDK Node;
  2. LDK Node builds and signs the transaction, persists the
     `(id, version) -> (txid, fee, rate, raw_tx)` prepared-transaction record
     **before** persisting BDK's changeset (or atomically with it) without
     broadcasting, and returns `(txid, fee, rate)`;
  3. Tender appends `(txid, fee, rate)` to `onchain_payments/<id>` (clearing
     any pending-bump marker);
  4. Tender calls LDK Node's idempotent broadcast for that prepared
     transaction (which ensures `raw_tx` is applied to BDK if absent before
     broadcasting).
- Every signed round that pays a send is a version of it, whoever started the
  round. The LSP can replace the wallet's splice-out with a round of its own.
  LDK carries the wallet's contribution into it, `user_splice_id` included,
  and raises `SpliceNegotiated` for it (Evidence). Were such a round missing
  from the record and confirmed, a paid send would read as `conflicted`, and
  the merchant could pay again. So the wallet matches a round to its send by
  `user_splice_id` alone. An attempt keeps one id across LSP replacements,
  while each fee bump requested by the wallet allocates a fresh
  `user_splice_id` stored in `bump_splices` (capped at 64) alongside the
  initial and replaced ids.
- A signature overrides a failure recorded for the same attempt, since the
  transaction may be broadcast. A failure never overrides a signature.
- The record keeps the `user_splice_id` of every attempt a retry has
  replaced. A late signature of one is a version of the send like any other,
  which ends the retries, and is logged as an error, since the send may pay
  twice. A late failure of one never ends an attempt LDK still has.
- **One rule ends a splice-out attempt: settling the send.** LDK's own
  reports are not enough (Evidence):
  - The wallet's signatures can leave before LDK persists that it has the
    LSP's. After a crash there and a force-close, LDK reports the round as
    failed, and never as signed.
  - A force-close can instead leave `SpliceNegotiated` queued inside LDK,
    where the wallet cannot see it.
  - The wallet's event loop can lag behind LDK's events, or have ended.

  So the wallet reads the listed channels (waiting or negotiating candidates
  and signed rounds), whether LDK still has a splice pending under any
  `user_splice_id` on the record, per-attempt round summaries (which ids have
  non-dead rounds or all rounds beaten 6 blocks deep) when a send has more
  than one id, and then asks LDK Node for the rounds of all of them in one
  call. In the reverse order, a splice signed and closed between the reads
  would show in neither, and reading per-attempt rounds after the combined
  snapshot could credit a newly signed round to an older snapshot. Settling a
  send, showing it and trying it again all go by this one answer. To settle,
  under the send's lock:
  1. each round that has confirmed is added as a version;
  2. at start (where every LDK answer comes from disk), or while running for
     attempts whose hand-over to LDK was refused or unknown, a `negotiating`
     send becomes `failed` if nothing is pending, no listed channel holds a
     waiting or negotiating candidate under any of its ids, and every round is
     dead (or there is none). While running, when no round of the send is
     `Signed` or `Undecided`, no listed channel holds a waiting or negotiating
     candidate under any of its ids, and every pending id of the send has been
     reported failed (the unfiltered pending answer stays true until LDK drops
     the event), each attempt LDK accepted (`splice_out` returned `Ok`, or LDK
     held live state for it at start or while running) ends in one of two
     cases:
     - its persisted `SpliceNegotiationFailed` arrived since the start;
     - it has at least one round, every round of that attempt is beaten 6
       blocks deep (`ANTI_REORG_DELAY`) and marked dead, and it is not
       pending.

     A round that merely reads dead is not enough while running, as a cancel
     or close drops the splice in memory before LDK persists it or queues its
     failure. This two-case rule holds only while a send has no fee bump under
     the same `user_splice_id` (a queued bump could outlive an earlier round's
     failure or six-deep loss). Because each wallet-requested fee bump uses a
     fresh `user_splice_id` in `bump_splices`, this two-case rule continues to
     hold for live settling. The failure reason is LDK's if its report of the
     current attempt's failure led here (kept in memory until the send leaves
     `negotiating`), else `interrupted`. A failure replayed from before the
     start is not remembered for live settling, because at start repair
     settles every send from disk.
- The wallet settles every send at start, and settles every open send on
  `SpliceNegotiated`, `SpliceNegotiationFailed`, `ChannelReady`,
  `OnchainWalletSynced`, and `SpliceTxStatusChanged`. A round dies with an
  event or a restart, so nothing polls:
  - on an open channel, once LDK drops it with the wallet's signatures never
    sent. LDK persists and reports that;
  - once another transaction spending the same funding, such as a close or a
    promoted sibling splice, is 6 blocks deep. LDK Node raises the status
    change event again then, and `ChannelReady` settles once a promoted
    sibling locks.
- **Which sends are open** is kept in memory. The start fills it, and a new
  attempt adds its send. A send stays open while it is `negotiating`, while
  LDK has a splice of it pending or a listed waiting or negotiating candidate,
  or while a round of it is neither confirmed nor beaten 6 blocks deep. The
  recorded state alone does not decide it, because a round of a `failed` send,
  or an unrecorded one of a signed send, can confirm too. Leaving out the rest
  is safe:
  - LDK Node follows a spend no further than 6 blocks deep (Evidence), so
    only a deeper reorg could change its answer, and it would not report one;
  - LDK has nothing left that could sign;
  - a read and a retry ask LDK Node themselves, so the set decides only when
    a record is brought up to date, never what is shown or allowed.

  A send leaves the set only with every confirmed round on its record. An
  answer that brings a late signature adds those rounds too.
- **Settling and open-set rules for direct sends.** A direct attempt is keyed
  by `OnchainOperationId { payment_id: PaymentId(id), version }` in LDK Node's
  `prepared_onchain_txs` namespace. Settling queries `prepared_onchain_tx` only
  while `attempt.built` is unset and before reading `node.fail_stop()`:
  1. if `prepared_onchain_tx` returns `Found(prepared)`, the send records the
     prepared transaction as a signed version with `attempt.built` and
     broadcasts it (a read shows `confirming` with `txid`, fee, rate and built
     amount even before Tender writes the record);
  2. if `prepared_onchain_tx` returns `CorruptPreparedOnchainTx`, background
     paths (startup repair, event loop and duplicate scans) log a warning and
     pass over the send without marking it `failed`, while `GET` and same-`id`
     `POST` answer `500`. A real KV I/O error fails the call or start without
     marking the send `failed`;
  3. if `prepared_onchain_tx` returns `None`, a `negotiating` direct send
     becomes `failed` only once every replaced splice-out attempt is over, at
     start (from disk) or while running when the node has not fail-stopped.
     While `fail_stopped` is set, a live direct send stays `negotiating` until
     restart reconciles `prepared_onchain_txs`.

  A direct send stays in the in-memory `open` set while `negotiating`, or while
  none of its direct versions is confirmed 6 blocks deep (`ANTI_REORG_DELAY`)
  and not all of them are conflicted 6 blocks deep (according to BDK's
  `tx_status` and `best_block_height`). At start, repair rebroadcasts every
  reconciled direct send and every already-signed direct send that still shows
  as `confirming` (passing over corrupt or absent prepared records for
  already-recorded sends and failing start on store or fail-stop errors).
  Retrying a failed send is allowed only when its record is `failed`, every
  replaced splice-out is over, and `prepared_onchain_tx` is absent.
- Versions on record come from `SpliceNegotiated` and from confirmed rounds
  only. `bump_onchain` also materializes unrecorded signed rounds in the same
  atomic write that persists a splice bump id, once it verifies a `Negotiated`
  candidate on a usable channel (and logs an error if a materialized round
  belongs to a replaced attempt). Otherwise a round LDK Node calls signed is
  one whose signatures may have left. It can still die, so it shows in a read
  and is never recorded.
- Versions of one funding are kept in the order they were negotiated, and what
  LDK built for the attempt is kept too, whichever of the two events of a
  round comes first. Nothing is promised across fundings (a bump carried over
  to a new funding, or two attempts). LDK Node's list groups the rounds by
  funding, and does not say which funding a round spends. The wallet follows
  the list for two rounds that the same transaction rules out, or that nothing
  has beaten yet, and else keeps the order they were recorded in. If that is
  not the order they were negotiated in, a `confirming` or `conflicted` send
  can name an older `txid`, fee and rate. Its state does not depend on the
  order, and neither does a retry. Once a version confirms, that one is named.
- When the outcome of asking LDK for a splice is unknown, the wallet records
  no failure, and settles the send. If LDK has the splice after all, the answer
  is the send. If the send is then `failed`, the answer is an error, as when
  LDK refuses the splice.
- Once a splice-in is signed, the wallet records its `txid`. Once a send is
  signed, and on each bump, the wallet appends that version's `txid`, and its
  fee and rate if LDK lists them, to the record without overwriting earlier
  versions, so whichever version confirms still matches the send. It does so
  before it acknowledges LDK Node's event. The store records immutable intent,
  signed versions and pre-signing failure (`failed`), never a final
  `confirmed` or `conflicted` state. Whether a signed send is `confirming`,
  `confirmed` or `conflicted` is derived on read from the node's current chain
  view and pending splices (including external splice-outs tracked by the LDK
  Node fork across later splices and channel closes, Boundaries), over the
  versions on record and the rounds LDK Node calls signed, whose fee and rate
  are known only while LDK lists them. It reports the confirmed version's
  `txid`, fee, rate and confirmations. While `confirming` or `conflicted`, it
  reports the latest recorded version's, else the latest signed round's, so a
  reorg takes a `confirmed` or `conflicted` send back to `confirming`. With
  neither, the send reads as recorded, except that a `failed` one reads as
  `negotiating` while LDK has a splice of it pending, a listed channel holds a
  waiting or negotiating candidate under any of its ids, or a round of it is
  not dead. That holds for the moment between the wallet handling a failure
  and LDK dropping its event, and after a reorg deeper than 6 blocks. Whether
  a splice of the wallet's is unlocked comes from LDK's pending splices. For
  `waiting` coins, the start of a splice-in and a send's `409`, an in-flight
  `negotiating` record counts too (a send's record counts until a round exists
  for its current `user_splice_id`, and LDK's pending splices are read after
  that). For a receive's `409` it does not count. A buy excludes the start of
  a splice, so no record precedes its splice there, and one that outlived its
  splice would refuse receives for nothing.
- At start, under exclusive startup ownership before the wallet serves
  requests (spec 04) and once it has handled the events LDK Node queued
  before the stop, the wallet reconciles its records with the channel's
  pending splices and LDK Node's prepared direct-send records:
  - a splice-in's record LDK has a pending splice for (matched by
    `user_splice_id`) resumes in that splice's state;
  - every send is settled (above). An unsigned one stays `negotiating` while
    LDK has a splice of it pending or a round of it may still confirm, and is
    else `failed`. This also covers a channel LDK no longer lists, for which
    it does not report anything pending in either case;
  - a direct-send or direct-bump record for which LDK Node holds a prepared
    transaction (matched by operation ID) appends that version's `txid`, fee
    and rate if missing, clears any pending-bump marker, ensures broadcast,
    and resumes in `confirming`;
  - an already-signed (`confirming`) send carrying a pending-bump marker for
    which LDK Node holds no prepared transaction clears the pending-bump
    marker and stays `confirming` with its existing signed version(s) (never
    marked `failed`);
  - an unsigned splice-in, and an unsigned direct send, is marked `failed`
    with `interrupted` only when LDK confirms no pending splice candidate on
    its listed channels, no pending splice request or event inside
    `ChannelManager` on any channel, a closed one included until LDK archives
    its monitor, no queued event, and no prepared direct transaction exists
    for it. That leaves it unsigned, with one exception (Failure Modes). The
    query does not match a `SpliceNegotiated` that a close left inside
    `ChannelManager`. A splice-in whose channel closed while its failure is
    still inside `ChannelManager` keeps its record until that event is
    handled, and fails with LDK's reason. Any send whose signed status is
    ambiguous or whose record cannot be decoded is never marked `interrupted`
    and never auto-retried;
  - a record that cannot be decoded is left as it is and passed over. It never
    refuses the start, stops the event loop or fails `/balance`. Any live
    splice-in whose record is missing or cannot be decoded, or any undecodable
    splice-in record, shows in `uncounted`, and any request naming an
    unreadable send by `id` (read, retry or bump) answers `500` naming it
    (Failure Modes).
- **A failed send is tried again only if nothing of it is left**: LDK has no
  splice pending, no listed channel holds a waiting or negotiating candidate
  under any of its ids, and LDK Node has no round that may still confirm, for
  any `user_splice_id` on its record. The wallet settles the send and begins
  the retry under one hold of the per-`id` lock. If LDK has only to drop the
  event of its failure, it does so soon after, and the refusal is brief. LDK
  does not raise an event for a splice it refuses, so the wallet settles the
  send itself then. Live settling already requires a persisted failure or a
  spend 6 blocks deep (above), so a `failed` send needs no further check
  before a retry, whether by splice or by a direct send.
- Coins reserved for a splice LDK dropped are freed by LDK Node at start
  (spec 00, Evidence).

### The CLI

- `tender address` prints a new address.
- `tender pay <destination> [amount | all] [--fee-rate <sat/vB>
  [--below-estimate]] [--id <id>] [--send-anyway]` takes a
  BOLT11 invoice or an address. The library parses which one it is. For an
  address the CLI makes the send's `id` (unless `--id` is given), prints it,
  and follows the send until it is `confirming` or `failed`, printing the
  `txid`, the fee, and the rate against the estimate.
- `tender bump <id> <sat/vB>` subscribes to `/events`, reads the send, and
  posts `/onchain-payments/{id}/bump`. It prints the replacement when returned
  immediately, otherwise waits on `/events` for a new `txid`, a terminal
  state, or `onchain_payment_bump_failed`. It re-reads on `lagged` or stream
  end and exits non-zero if unchanged, so it does not keep waiting on an ended
  or lagged stream, while still waiting on an open stream until the bump
  settles or Ctrl-C. On an ambiguous transport error after sending it reads
  the send instead of re-posting.
- `tender balance` prints each pending part with its reason.

## Boundaries

- The library owns:
  - when to splice in and what to splice;
  - fee-rate resolution, and the refusals above;
  - the wallet's records of sends and splice-ins;
  - reconciling those records at start.

  The decisions are pure functions in the core, over values the node shell
  reads. The daemon and the CLI translate.
- LDK owns the splice protocol, coin selection, coin reservation, and the
  RBF rules.
- The wallet relies on its forks for what upstream lacks (Evidence):
  - LDK Node:
    - a public funding-fee estimate;
    - a splice-in of an exact caller-chosen set of confirmed, unreserved
      coins (refusing if any outpoint is unavailable, so coins confirmed
      after the wallet's decision cannot enter unchecked, and verifying the
      built contribution against the caller's expected total, maximum fee
      and fee rate before locking inputs or committing to LDK);
    - a query (`splice_request_pending`) for whether LDK still tracks a
      splice request by `user_splice_id` in channel state or in
      `ChannelManager`'s pending events, on closed channels too, callable
      before `Node::start` so startup reconciliation does not drop an active
      splice-in;
    - an event when LDK Node discards a negotiated or signed splice round
      the wallet contributed to (channel closed, sibling superseded,
      confirmed conflict, or abandoned before broadcast), carrying its
      `user_splice_id` and `txid`;
    - a maximum fee rate the caller sets on every splice and bump;
    - the most a splice-out can send at a rate, a balance too low for one
      told apart from a splice refused for now;
    - pending splices on `ChannelDetails`;
    - tracking external splice-outs' confirmation status, conflicts and
      reorgs across later splices and channel closes;
    - a query for the rounds of the splice-outs made under given
      `user_splice_id`s, each with whether it can still confirm, the status
      change event raised again once a competing spend is 6 blocks deep, and
      a splice-out it cannot follow cancelled before our signatures reach
      LDK;
    - a caller-chosen `user_splice_id` on every splice call and its events,
      with the contribution's amount and fee returned;
    - an event for each on-chain sync that changed the wallet's transactions
      or its chain tip;
    - the on-chain wallet's unspent outputs, with their confirmation status
      and lock state;
    - an on-chain wallet transaction's status by txid, confirmed conflicts
      and reorgs included;
    - the most a direct on-chain send can pay at a rate, and confirmed-only
      coin selection on direct sends;
    - a caller-supplied durable operation ID on direct on-chain sends and
      RBF bumps, persisting the operation-ID-to-transaction mapping before
      broadcasting (with lookup by operation ID and idempotent broadcast) so
      recovery distinguishes definitely-unsigned from signed or
      possibly-broadcast sends.
  - rust-lightning:
    - RBF eligibility decided per splice;
    - contributions only in splices their owner initiates.

  Both rust-lightning patches change what a node says to its peer (spec 00,
  Constraints), so both ends run them.
- The wallet relies on the LSP to:
  - lock splices the wallet contributes to at a depth of one (at least one
    for safety, Constraints);
  - accept RBF of them;
  - initiate its buys only in splices of its own.

## Failure Modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| A splice-in's negotiation fails (the LSP disconnects or aborts) | `splice_in_failed` with why. The coins show as pending again and are spliced in at the next trigger | The wallet's, on chain. LDK Node frees the coins' reservation when LDK discards the contribution (spec 00, Evidence) |
| The built splice-in contribution mismatches what the wallet decided | `splice_in_failed` with `contribution_mismatch` once. LDK locks nothing and commits nothing, no record is left behind, the event loop keeps running, and the coins are decided on at the next trigger | The wallet's, on chain |
| A signed splice-in round is abandoned by LDK before broadcast | `splice_in_failed` with `abandoned`. Its record is removed and its freed coins are decided on at the next trigger | The wallet's, on chain |
| A sibling splice round locks and supersedes an unconfirmed splice-in | `splice_in_failed` with `superseded`. Its record is removed. Coins it signed that the winner does not spend stay locked until the winner is 6 blocks deep (row below), then are decided on at the next trigger | The wallet's, on chain |
| A sibling round, a fee bump or the LSP's own splice, replaces a signed splice round and locks (known limitation) | Coins of the replaced round that the winner does not spend stay locked until the winner is 6 blocks deep, about an hour. Until then they are missing from `pending`, with `uncounted` true while no other splice-in is in progress (row below). LDK Node keeps their lock to LDK's reorg depth (`ANTI_REORG_DELAY`, 6): the replaced round carries this node's signatures, and a one-block reorg can let it confirm instead, so releasing the coins earlier could double-spend them | The wallet's, on chain |
| The wallet's splice locks at one confirmation, a reorg removes it and LDK closes the channel, and a fee-bump round that spends none of its coins, or another spend of the old funding, confirms instead (known limitation) | The coins only its rounds spent, the dead splice's and every losing fee bump's, stay locked, missing from `pending`, with `uncounted` true while no other splice-in is in progress (row below). Nothing releases them. LDK Node keeps a signed round's coins until a confirmed transaction spends one of them, since releasing them while a round can still confirm could double-spend them, and here none ever does | The wallet's, on chain, unspent |
| The LSP fails the wallet's splice after sending its `commitment_signed` | LDK closes the channel (LDK `channel.rs:2122-2138`, a `tx_abort` once the peer's `commitment_signed` is in). The splice's coins stay locked, missing from `pending`, with `uncounted` true while no other splice-in is in progress (row below), until the close is 6 blocks deep, because the round may already carry this node's signatures, and LDK keeps such inputs reserved until then (LDK `channel.rs:7952-7954`, "Committed funding remains reserved until the closing transaction has enough confirmations") | The wallet's, on chain, if the close confirms on the old funding. If the LSP broadcasts the splice after the close and it confirms, they are in the closed channel's new funding, which LDK's monitor adopts once it is 6 blocks deep |
| Coins stay locked by a dead round (rows above) while another splice-in is in progress (known limitation) | While the later splice-in is negotiating with no LDK candidate yet, the locked coins are counted in `pending` as part of it. Once it has a candidate, they are in neither number and `uncounted` is false. The balance flags these coins only while no splice-in candidate is live (`crates/node/src/balance.rs`, `locked_coins`) | The wallet's, on chain |
| The daemon restarts while a splice-in or send is negotiated | Once LDK reports nothing pending for the `id` across its channels and queued events, and for a send LDK Node has no round that may still confirm, a send is `failed` with `interrupted` (with LDK's reason if LDK Node had queued its failure) and a splice-in removes its record and raises `splice_in_failed` with `interrupted`, deciding on its coins again at start. A splice-in whose failure LDK still holds raises it with LDK's reason once that event is handled, and counts as negotiating until then | The wallet's. Nothing was signed |
| A channel closes once a splice's signatures can leave, and the daemon restarts while LDK's `SpliceNegotiated` is still inside `ChannelManager` (known limitation) | `splice_in_failed` with `interrupted`, although the splice can still confirm. The later event finds no record and raises nothing | The wallet's |
| A send is recorded as `negotiating` and LDK never got it, with the daemon still running, because the write returned an error though the store kept it, or LDK refused the splice and recording that failed | The send stays `negotiating` until it is next settled, at the latest at the next start, and is then `interrupted`. A `POST` with its `id` settles it and tries again. Until then any other send answers `409`, and no splice-in starts | The wallet's. Nothing was signed |
| The daemon restarts after a splice is signed, before it locks | Reconciled: the splice-in or send resumes in `confirming` | The wallet's, in the channel once it locks |
| An on-chain sync reads a backend that has not seen the wallet's broadcast splice yet (a load-balanced Esplora whose replicas lag), evicting it | Its spent coins are listed again, still locked. `uncounted` is falsely true while the splice has locked and its coins are listed that way, until a later sync makes the splice canonical again. A sync in the same second as the eviction does not do that (Evidence) | The wallet's, in the channel once the splice locks. The coins stay locked meanwhile |
| The daemon restarts while a locked splice is evicted that way | The coins stay locked across the restart, because the splice's round is on record as their owner until it is 6 blocks deep (Evidence). `uncounted` stays falsely true as above. After a lost record `tenderd` also warns, falsely, that the coins are held | The wallet's, in the channel |
| A store write of the wallet's lock owners, of the locks an owner change moved, or of the wallet's pending changes before a retirement fails or is abandoned (known limitation) | LDK Node stops itself, as it does for a payment write whose outcome is unknown: after it no lock moves, no coin selection starts, and a selection that was running keeps its locks, since the write may have landed. The next start reads the owners again. A store fault that persists stops every start | The wallet's. Each coin keeps the lock the last completed write gave it |
| A store read of the lock-owner record or of its marker fails at start | The node does not start. The build fails with `BuildError::ReadFailed`, nothing is written and every lock stays. A supervisor's restart tries again, and a store fault that persists stops every start (Evidence) | The wallet's, on chain, and in the channel |
| The lock-owner record is lost: deleted beside its marker, damaged, or holding an `Owner` variant the running revision does not know, as after a rollback (known limitation) | LDK Node rebuilds it from the locks, each locked coin held for a reason unknown, and splices work again from that start. The rounds LDK lists get their coins back and can be signed, as can their fee bumps. `tenderd` warns at each start while this applies, saying at the rebuild why the record was lost, and `uncounted` is true while a held coin is unspent. A held coin is unlocked only once a transaction spending it is 6 blocks deep, which for some never happens: a reservation or negotiation the restart dropped (the likeliest), a round signed and then abandoned, a live round abandoned after the rebuild, a coin of a replaced round that the promoted one does not spend, a round of a closed channel that never confirms, a promoted round that never confirms, a failed channel open, or a lock whose owner was never written. A coin held for good stays held through later rollbacks. A force-close that needs fees can still spend a held coin (Evidence) | The wallet's, on chain. For a coin a promoted splice spends, the funds are in the channel. Spending a held coin from the seed while a signed round can still confirm can invalidate the channel's funding |
| The lock-owner record and its marker are both gone, or the record decodes but does not cover the locks: an older version that keeps no record ran on the store and locked coins in between, or damage changed an outpoint and nothing else (known limitation) | Nothing detects either. The start can free the coin of a promoted splice that has yet to confirm, so that another spend of it can invalidate the channel's funding (Evidence) | The channel's funds, both sides' balances, are at risk if the coin is spent again |
| The LSP's LDK Node, on a revision with the lock-owner record, stops cleanly while its LSPS2 buy loop or its broadcast loop is inside any armed write: the lock owners or the locks an owner change moved, for a splice it serves or a channel open it broadcasts (LSP-side, and unreachable for the wallet, which does not serve buys or open channels) | The stop drops the write mid-flight, so the node records an unknown outcome and fail-stops. That `Node` object cannot start again (Evidence). The store is left as a crash at that point leaves it, and a rebuild, which every process start is, recovers. The wallet's own node reaches the same end only through a write slower than its stop waits. Its owner-retirement task is aborted once 5 s pass with no task finishing, and its event handler after 30 s (LDK Node `src/runtime.rs:207-232`, `src/config.rs:206-209`), so `tenderd` exits 74 instead of 0 and the restart recovers | The LSP's, on chain, locked as the last completed write left them |
| A sync drops the parent of a coin the wallet signed into a splice from its view between the signing and its record, or before a start adopts the splice | The record takes every coin LDK Node signed, whatever the view says, so the coin stays locked until the splice or a conflicting spend is 6 blocks deep (Evidence) | The wallet's, in the channel once the splice locks |
| LDK reloads an older signing session for a coin the wallet has since committed to another channel or a channel open (unreachable while the wallet has one channel and does not open any) | LDK Node checks every input against the other owners again, refuses to sign and cancels the splice, so no second spend leaves the node. The coin stays locked by both owners until both have retired (Evidence) | The wallet's, on chain |
| A splice round's promotion is queued in LDK's deferred monitor updates as the channel force-closes, and the wallet reads the monitor while it flushes | LDK Node reads the monitor's funding before and after the outputs it watches, and keeps the round's coins locked if the funding moved, until the winning round is 6 blocks deep (Evidence) | The wallet's, on chain |
| The chain backend refuses LDK's fee bump of a closed channel's sweep: its relay policy asks for more than LDK's 253 sat/kW on top of the old fee, a fee spike raised its mempool minimum, or it counts the fee of an unconfirmed spend of the sweep's own output | Nothing changes in the balance: the closed channel's funds stay behind `uncounted` until a sweep confirms, as for any sweep. LDK records the replacement before broadcasting it and is never told of the refusal, so it rebroadcasts the replacement, not the original, at each new block, and bumps from the replacement's fee. LDK Node's own report names a refused replacement as the latest spend meanwhile (Evidence, Open Questions) | The wallet's. The original or a replacement confirms and pays the wallet, and the sweeper then records that transaction as the spend |
| Fees are high for what a closed channel's outputs are worth: an output, new or left behind when only part of its sweep confirmed, is worth no more than its own input fee, or a new batch of outputs cannot pay its fee and a non-dust output (known limitation) | The sweep waits for fees to fall, with no event and no log line, however long that takes. A new output is `closing` with no `unlock_height` meanwhile, and one left behind stays behind `uncounted`. While the wait is for a batch or an output left behind, LDK also rewrites its whole sweeper state every 30 s and tries one waiting output or batch per run, which can delay other sweeps by a run each (Evidence) | The wallet's, on chain in outputs only it can spend |
| Fees rise while a sweep of several outputs is unconfirmed, past what some of them are worth (known limitation) | LDK bumps the whole batch, so the larger outputs pay for the smaller ones. Compared with sweeping the larger ones alone, the wallet loses the sum, over the smaller ones, of each one's input fee minus its value. Two things bound that: the sweep must still pay a non-dust output, and LDK Node caps every fee estimate at 2,000 sat/vB, a rate it does not expect to reach. None of the wallet's own fee limits covers a sweep (Open Questions). The alternative, leaving the sweep at its old fee, would hold back the larger outputs' full value until fees fall (Evidence) | The wallet's, less the fee |
| The daemon crashes during a direct send or direct bump after LDK Node signs and persists it, before Tender records `txid` (including between BDK changeset persist and `payments/` / `pending_payments/` write) | Reconciled at start through the durable operation ID. `txid` is appended, `broadcast_prepared_onchain_tx` re-applies any missing BDK/payment/tracker records and queues broadcast (restoring evicted-send protection and tip-change rebroadcast), and the send resumes in `confirming`. It is never marked `interrupted` or retried as a duplicate | The amount is the recipient's once the transaction confirms. The rest stays the wallet's |
| LDK Node's `prepared_onchain_txs` record for an unrecorded direct send is corrupt | Startup repair, event loop and other-`id` duplicate scans log a warning and pass over it (leaving the send untouched and never marking it `failed`). `GET /onchain-payments/{id}` and same-`id` `POST` answer `500`. LDK Node may still rebroadcast the transaction if it had already been applied to BDK, and because the duplicate scan skips it, a new `id` to the same address and amount is not flagged | Custody unaffected. Sending under a new `id` while the corrupt record's transaction may confirm can pay twice |
| A direct send is requested after any close while the closed channel is still unresolved (known limitation) | Refused with `503` (`channel-unusable`) while no channel is listed and `lightning_balances` is non-empty: through `to_self_delay` after a holder force-close, while any HTLC remains unresolved on the closed channel's monitor, or until 6 confirmations after a cooperative or counterparty close. Once outputs release to `OutputSweeper`, direct sends succeed even while `OutputSweeper` tracks confirmed sweeps for 4,038 blocks. If a used zero-conf channel closes and its funding never confirms, `ClaimableOnChannelClose` never clears, so direct sends stay refused until a new channel opens | The wallet's. Confirmed coins stay available to pay force-close anchor and HTLC claim fees |
| Coins held over the fee limit | `fee_over_limit` in `pending` with the estimate and the limit, `splice_in_held` once per hold, and again after a restart, reaching a client only if it is subscribed when the first decision that holds the coins sends the event | The wallet's, on chain |
| A send's resolved fee rate is over the limit, or its amount over the maximum | `422`, naming the estimate and limit, or the maximum. Nothing is recorded | Nothing moved |
| A Lightning send over the limit LDK reports for the next HTLC | Its amount alone over the limit: `422` before it is tried, naming that limit. Its amount within it, but not with its routing-fee limit, and the node finding no route as it begins: `422` naming both limits, or `503` with no snapshot of the network | Nothing moved |
| A third party pays small coins to the wallet's addresses | They wait as `fee_over_share`, or `below_fee`, until they make a splice worth its fee. While they stay held as `fee_over_share`, each change in the held set that the driver observes raises one `splice_in_held`: coins that confirm in the same sync raise one together, and a fee change that moves a coin across its input fee raises one, at most once per 600 s estimate refresh. A decision that is not a fee hold (a splice, `below_fee`, `below_dust`) does not raise one. Each splice they start costs the payer more than three times its fee, about 1,500 sat at 2 sat/vB | The wallet's, on chain |
| A send or a receive needing inbound while the wallet's splice is unlocked | `409` with the splice's `txid` once signed and confirmations | Nothing moved |
| A receive needing inbound while a splice-in or a send is starting, or queued behind another receive's buy | It waits up to 10 s, then `503` (`splice-starting`). Asked again once the splice has begun, it gets the `409` above | Nothing moved |
| A send while a receive buys capacity or a splice-in is starting | It waits up to 10 s, then `503`, or `409` if its `id` already names a send that is in its way. A buy from an LSP that does not answer can take longer than that. An earlier request for the same `id` may be about to send, so only the `id` is safe to repeat | Nothing moved by this request |
| A send's `id` is repeated while the first request for it is stalled, as by a store that does not answer | `503` after 10 s, saying that the send's state is not known. Only the same `id` is safe to repeat | As for any send |
| The node fail-stops before or while a send is made | `503` with the cause. Nothing is recorded if the fail-stop is seen before the attempt is written. If the node fail-stops while LDK Node is asked for a splice-out, the attempt is recorded as `failed`. If it fail-stops while preparing a direct send, the call leaves the record `negotiating`. If the prepared record landed before the fail-stop, `GET` reads `confirming` and the next settle records `signed` live, though broadcast happens only after restart. Otherwise restart repair settles it `interrupted`. After a restart the same `id` tries again if it settled `failed` | Nothing moved unless the direct send's prepared record landed before the fail-stop, in which case restart broadcasts it once |
| LDK takes a send's splice, and the write of what it built fails | `500`, saying that LDK has the send. The send goes on as `negotiating`, and what LDK built is recorded once it is signed, if LDK lists it then. A `POST` with the same `id` is `409` | As for any send |
| LDK Node prepares a direct send, and the write of `signed` fails | `500` (`record-failed`), and the call does not broadcast. If the write did not land, the record stays `negotiating` while `GET` reads `confirming` from `prepared_onchain_txs`, and the next sync, same-`id` `POST` (`409`), or restart records `signed` and broadcasts. If the write did land, restart repair or LDK Node's tip-change rebroadcast broadcasts it. Only the same `id` is safe to repeat | As for any send |
| Deposits keep confirming less than 6 blocks apart while some bought invoice is always open | Each new deposit restarts the wait, so none is spliced in, and `pending` shows them as `waiting`. A shop with steady deposits and large receives can reach this unprovoked. Someone sending it a coin every few blocks can cause it, at the cost of the coins | The wallet's, on chain |
| A bought invoice's caller goes away before getting it | Coins wait for an invoice no one can pay, until it expires or the wait ends at 6 confirmations | The wallet's, on chain |
| A bought invoice is paid while the wallet's splice is unlocked: after the wait's end at 6 confirmations, or after its expiry, which LDK allows for 2 hours | The LSP holds the payment, then forwards it if the splice locks in time, or fails it back and the payer can retry | The payer's until the LSP forwards it |
| A send's negotiation fails | `failed` with why. A `POST` with the same `id` tries again, unless LDK still has it or a round of it may still confirm (rows below) | Nothing moved |
| LDK reports a send as failed though the wallet's signatures left: the process dies after sending them and before LDK persists its channels, or the LSP commits and closes, and the channel is then force-closed | `confirming`. `confirmed` if its transaction confirms. If the close does, `conflicted` at its first confirmation, then `failed` (with LDK's failure reason if reported since the start, else `interrupted`) once it is 6 blocks deep. A `POST` with the same `id` is `409` until then. A client that sends again under a new `id` before then can pay twice | The amount is the recipient's if the transaction confirms, else the wallet's |
| A channel closes on a splice-out the LSP signs first, after the monitor update that holds the round is queued and before it is written | Stays `negotiating` while running until the monitor write finishes (turning it `confirming`, then as the row above) or a persisted failure arrives or a round is beaten 6 blocks deep. LDK sends the wallet's `tx_signatures` only after the monitor update is persisted, so a restart before that write either resumes `negotiating` from the persisted `ChannelManager` or settles `failed` (`interrupted`) for good | As the row above |
| The LSP stalls a splice-out for good (known limitation) | The send stays `negotiating`, or `confirming` once the LSP has committed, across reconnects and restarts. It cannot be cancelled once LDK has the wallet's signatures. Other sends, splice-ins and receives needing inbound wait. Only a force-close ends it. The send is `failed` at once if the LSP had not committed, else as two rows above. No surface closes the channel, so the user has no way out | The wallet's, in the channel until a round confirms. The LSP is trusted for liveness |
| A splice locks at one confirmation, a later send spends its output, and a reorg removes the splice, on which LDK closes the channel. Another spend of the old funding then confirms. Or a zero-conf funding that a send spends never confirms (known limitation) | The funding the send spends never exists, so nothing can confirm for it or against it. It stays `confirming`, or `negotiating` if its signatures never showed as sent, for good. Its `id` answers `409` for good, and it holds nothing else back once LDK has dropped the splice. Once the user verifies independently on chain that the superseded funding was spent by another confirmed transaction (an absent confirmation alone does not prove it will never confirm), the user may send again under a new `id` | The recipient got nothing. The amount is still part of the balance of the channel LDK closed. A zero-conf funding that never confirms is as spec 00's Failure Modes say |
| The blocking task asking LDK for a splice panics after LDK accepted it, and before the wallet queries LDK the channel persists a resumable round, drops it in memory without persisting the failure, and the process crashes (multi-fault edge case) | Live settling sees no accepted mark, pending id, candidate, or round, so it records `failed`. A retry under the same `id` or a new `id` can pay a second time if the crash restores the earlier round and it confirms | At risk: up to the send's amount (the recipient can be paid twice if both the restored round and the retry confirm, and otherwise the funds are the wallet's) |
| A send bid low sits unconfirmed | `confirming`. Further splices and receives needing inbound are refused until it confirms and locks. `bump` replaces it. The wallet cannot CPFP it, because it does not own an output of a splice-out, and the new funding is spent only by a TRUC commitment, which BIP 431 forbids an unconfirmed v2 parent (Evidence) | The amount is the recipient's once a version confirms. The rest stays in the channel, the wallet's |
| An `all` splice-out sent below estimate is later bumped (channel-only RBF) | Refused with `422` (`bump-insufficient-funds`), with no on-chain coins spent and the bump id popped from the record | The wallet's: the original splice stays `confirming` |
| Peer disconnects while a splice bump is queued in `quiescent_action` | LDK keeps the bump queued until reconnect. Another bump attempt answers `409` (`onchain-payment-bump-in-progress`), and `tender bump` waits (Ctrl-C stops waiting) | The wallet's: the original splice stays `confirming` until the bump negotiates and signs |
| LDK Node's `prepared_onchain_txs` record for a pending direct bump is corrupt | Startup repair, event loop and duplicate scans log a warning and pass over it (keeping `pending_direct_bump`). `GET`, `POST` and `bump` on that `id` answer `500` (`record-failed`) | Custody unaffected. Either the original or the prepared bump transaction may confirm |
| A splice the wallet signed never confirms | Its coins and the channel's new funding stay pending. The old funding is still unspent and both commitments are valid, so either side can close on the old funding (inference from BOLT 2, "payments must be valid for all splice transactions"). Once a close on the old funding confirms, a splice-out send moves to `conflicted` (`onchain_payment_conflicted`) and can no longer be bumped, and a splice-in raises `splice_in_failed` (`conflicted`) while its freed coins wait as `no_channel` for the next channel | The wallet's, as of the old funding |
| The LSP is unreachable when a send needs a splice | `503`. Nothing is recorded | Nothing moved |
| A deposit is reorged out and its sender double-spends it, before the splice reaches the LSP's depth | The splice never confirms. Once the double-spend confirms, the wallet raises `splice_in_failed` (`conflicted`) and the splice's part leaves `pending` | Nothing of the wallet's: the deposit was never confirmed for it |
| The same, after the LSP has locked at its depth | The channel rests on a funding that will not confirm (inference, as spec 00's double-spend row) | At risk: the LSP's, for what the wallet spent of the deposit over Lightning. The LSP's depth bounds how deep a reorg this needs |
| The LSP and the wallet start a splice at once (quiescence tie) | Nothing. The LSP's goes first, and the wallet's waits for it | Unaffected |
| The wallet's records (`tender` namespace) are wiped, LDK Node's store kept | Detected at start: missing `tender / "" / schema_version` beside existing LDK state refuses startup (`TenderNamespaceMissing`, spec 04), blocking on-chain send retries until an explicit recovery action acknowledges ledger loss. Residual undetectable loss: selective deletion of individual `onchain_payments/<id>` keys while `schema_version` remains, or a full store wipe followed by seed-only restore | Custody of existing balances is unaffected, **but** losing `onchain_payments` is a payment-safety failure: reusing a prior `id` after ledger loss can trigger a duplicate on-chain payment, and absence of a transaction on chain cannot exclude a previously signed or in-flight payment (clients must never reuse prior `id`s after ledger loss without independent confirmation) |
| A splice-in or on-chain send record cannot be decoded | The node still starts and `/balance` still answers. Any request naming an unreadable send by `id` (read, retry or bump) answers `500` naming the record, blocking duplicate sends on an ambiguous record, and a live splice-in whose record is missing or cannot be decoded, or any undecodable splice-in record (which may be a negotiation not yet in `splice_details`), shows in `uncounted`, not `pending`. Unlocked-splice checks still read LDK's pending splices. The duplicate scan for requests under another `id` skips unreadable records | Custody unaffected. Ambiguous sends are blocked rather than retried |
| The wallet closes the channel by force, as LDK does when a payment it sent is past its expiry and the LSP is gone | The channel's funds leave `spendable_msat` and stay behind `uncounted` until a commitment confirms. The wallet broadcasts its own once it has confirmed coins to pay for it, and without any it waits for a deposit or for the LSP's commitment (spec 00, Channel type). Once the wallet's confirms, its output is `closing` with an `unlock_height` the LSP's `to_self_delay` away, then the sweep's coins as in the row below. Payments that were on the channel stay behind `uncounted`. If the LSP's confirms instead, it is as the row below | The wallet's. Spec 00's Failure Modes say what is at risk while the close waits |
| The LSP closes the channel by force | `uncounted` until its commitment is six blocks deep. Then `closing` with no `unlock_height` until LDK's sweeper spends the output, within about 30 s unless it waits for fees to fall (below). Then the sweep's coins in `pending`, which wait as `no_channel` for the next channel. `uncounted` clears once the on-chain wallet has the sweep confirmed. Payments that were on the channel are behind `uncounted` | The wallet's, on chain |
| The LSP's own transaction spends an output LDK's sweeper tracks, as it can when the wallet closed on a revoked state (known limitation) | Until the sweeper builds its own spend, `pending_msat` still counts the output as `closing`. From then on `uncounted` stays true until the LSP's transaction is 4,038 blocks deep, about four weeks, as LDK tracks the output that long (Evidence) and the on-chain wallet has no record of a transaction that pays it nothing | The LSP's: the wallet lost that output |
| A channel closes, or a splice locks, while the balance is read | It is read again, up to three times in all. A channel that changes across each is left out of both numbers, with `uncounted` true, until the next read | Unaffected |
| A node on the route holds a send, or the LSP does not answer it | Its amount and fees leave `spendable_msat`. From the stuck-send threshold on it is `outgoing`, until it succeeds, fails, or LDK closes the channel for a payment past its expiry | The payment's: the payee's once it reveals the preimage, else the wallet's again |
| The wallet restarts with a send in flight | The send is `outgoing` at once, however young, as the wallet does not remember when it was sent | As the row above |
| LDK has released a closed channel's output, and its sweeper does not track it yet or the on-chain wallet has not synced it (known limitation) | The funds are in neither number and `uncounted` is false, for as long as LDK Node takes to handle the event, or until the next on-chain sync. It is longer if handling the event fails and is replayed. LDK Node does not expose anything that says so | The wallet's, on chain |
| The LSP closes the channel while coins wait to splice in | The coins wait as `no_channel` for the next channel | The wallet's, on chain |
| An activity hook hits a KV I/O error or node-read error in startup replay or the live event loop | Replay or the loop stops before `event_handled()`, leaving the event unacknowledged to replay idempotently on restart. Pruning and reconciliation never run before `event_handled()` | Unaffected |
| An existing activity row, close-tx metadata record, or checkpoint metadata record is corrupt | The corrupt record is passed over untouched with a warning, `corrupt_rows_present` stays true to suspend `un_` reconciliation, payments keep running, and `Wallet::activity` surfaces an entry-level or page-level error | Unaffected |
| A late confirmed sweep or claim attaches after a channel close entry finalized | The `cc_` entry updates under the writer lock with the attached payout and fee, and adjusts the in-memory settled sum by the delta difference | Unaffected |

## Constraints

- Every coin the wallet splices in is confirmed and worth more than its
  input fee, in a splice whose fee is within the splice-in fee share and
  that adds at least LDK Node's 546 sat dust limit.
- The wallet never closes the channel to make a send.
- Rates are integers, in whole sat/vB on a surface and sat/kWu in the core.
  There are no floats.
- A send that names its rate pays exactly that rate. One that does not is
  held to the limit.
- The wallet's splice depths are 0 inbound and 1 outbound. The LSP's inbound
  depth is at least 1.

## Evidence

Read on 2026-12-04 at rust-lightning `1040fee89`, LDK Node `ed9f725`, LDK
Server `86a22ab`, checked on 2026-12-05 at rust-lightning `d94367cbb`, LDK
Node `681da29` and LDK Server `ba5c446` (with the receivers' answers to a
refused `tx_init_rbf` read on 2026-12-08 at the same revisions, and external
splice-out tracking read on 2026-12-11 at LDK Node `21aee69`), and re-verified
on 2026-12-25 at the current pins of spec 00: wallet rust-lightning
`b050555cf`, LDK Node `a56fe9d`, `bdk_wallet` 3.2.0, bdk `1028b3f`, and LSP
LDK Server `3c4a656` (pinning LDK Node `8902f23` and rust-lightning
`8653ce2e1`), whose line numbers are given below. The bolts master is
`191462825`.

- Upstream rust-lightning (`v0.3-rc4`, commit `ed992d1e0`) refused to RBF a
  splice on a channel whose own `minimum_depth` is 0 or when either splice
  depth is 0, stating: "Any zero-conf setting ... still does, since a funding
  scope may then be considered locked in before its transaction confirms".
  Re-verified on 2026-12-25 at the pinned fork `b050555cf`: `is_rbf_compatible`
  (`lightning/src/ln/channel.rs:13733-13754`) refuses RBF only when the channel
  type requires `option_zeroconf`
  (`self.funding.get_channel_type().requires_zero_conf()`) or when any
  negotiated splice candidate has effective `minimum_depth == 0`. Both the
  sender (`can_initiate_rbf`, `channel.rs:13796-13803`, which also checks
  `rbf_would_join_counterparty_splice`) and the receiver
  (`validate_tx_init_rbf`, `channel.rs:14549-14615`) check `is_rbf_compatible`,
  and the receiver answers a refused `tx_init_rbf` with `tx_abort`, keeping the
  channel (`RbfUnavailable`, `channel.rs:14582`). Inference: on a channel
  opened at zero confirmations without the `option_zeroconf` channel type, a
  splice whose effective depth is nonzero at both ends (such as one the wallet
  contributes to) can be RBFed, while a zero-conf LSP-only buy splice cannot.
- BOLT 2, "The `tx_init_rbf` Message": "MUST NOT send `tx_init_rbf` if it has
  previously sent `splice_locked`" and "MUST NOT send `tx_init_rbf` if
  `option_zeroconf` has been negotiated". The rationale: "Since splice
  transactions always spend the current channel funding output, the RBF
  attempts automatically double-spend each other. We thus disallow RBF when
  `option_zeroconf` has been negotiated, because that creates a risk of losing
  funds." For the receiving node: "If `option_zeroconf` has been negotiated:
  MUST send a `warning` and close the connection or send an `error` and fail
  the channel". BOLT 9 lists `option_zeroconf` (bits 50/51) as "Understands
  zeroconf channel types", in contexts `INT`. rust-lightning sets it only as
  optional in its init features (`lightning/src/ln/channelmanager.rs:18831`),
  and LDK does not propose a channel type with it. Inference: the channel type
  does not include `option_zeroconf`, and the per-splice rule keeps the
  rationale, as a splice is bumped only while no `splice_locked` has been sent
  for it. On a reading of "negotiated" as both init messages offering the bit,
  the rule departs from the text (Open Questions).
- A node's depth for a splice is the larger of its own settings that
  apply: its outbound depth if it contributes inputs or outputs, its inbound
  depth if the peer does (`splice_minimum_depth`,
  `lightning/src/ln/channel.rs:5230-5239`).
  Each end uses only its own settings. A side contributes if it adds inputs other than
  the shared one, or outputs, the shared output counting for the initiator
  (`has_local_contribution` and `has_remote_contribution`,
  `lightning/src/ln/interactivetxs.rs:689-732`, 2110-2115). Inference: a
  pure splice-out contributes an output, so the LSP's inbound depth applies
  to it.
- `funding_contributed` queues a contribution while the channel is busy
  (`channel.rs:13891-14032`). An acceptor with a queued contribution merges
  it into the peer's `splice_init` (`resolve_queued_contribution`, 14405-14450;
  `splice_init`, 14452-14546), and answers with
  `Abort(FeeRateTooHigh)` when the peer's rate is over the queued
  contribution's maximum (14431-14432). Re-verified on 2026-12-25 at
  rust-lightning `b050555cf`: when
  `ChannelConfig::contribute_only_to_own_splices` is set
  (`channel.rs:14421-14425`), `resolve_queued_contribution` returns
  `Ok((None, spliceable_balance))` on a fresh counterparty splice or a
  counterparty-only RBF, so the queued contribution neither merges into nor
  aborts the peer's splice.
- BOLT 2, Quiescence, Rationale: "If both sides send `stfu` simultaneously,
  they will both set `initiator` to `1`, in which case the 'initiator' is
  arbitrarily considered to be the channel funder (the sender of
  `open_channel`)".
- `splice_init` carries `funding_contribution_satoshis`,
  `funding_feerate_per_kw`, `locktime`, `funding_pubkey` and
  `require_confirmed_inputs`, and does not carry a depth
  (`lightning/src/ln/msgs.rs:453-467`; `splice_ack`, 473-483). Re-verified on
  2026-12-25 at rust-lightning `b050555cf`: the rate is a `u32` in sat/kWu,
  and LDK casts the contribution's rate to it with `as u32`, unchecked
  (`lightning/src/ln/channel.rs:15875`).
- The LSP's LDK Node (re-verified on 2026-12-25 at `8902f23` via LDK Server
  `3c4a656`) does not serve an LSPS2 buy on a channel with a client splice
  pending. It leaves the buy listed "to be served once the channel is free"
  (`src/liquidity/service/lsps2.rs:1432-1480`, comment at `:1448`), serves it
  on `ChannelReady` (`src/event.rs:2754-2766`), and fails it once its
  `valid_until` passes, if its HTLC has not been failed back first (below).
- Re-verified on 2026-12-25 at LDK Node `a56fe9d`: upstream splicing uses
  `splice_in` (`src/lib.rs:2455`), `splice_in_with_all` (`:2509`),
  `splice_out` (`:2624`), `splice_out_max` (`:2681`), and
  `bump_channel_funding_fee` (`:2986`). Upstream failed each with the
  fieldless `Error::ChannelSplicingFailed` and kept both the funding estimate
  and `max_splice_out_output` (`src/lib.rs:3867-3882`) private. The fork at
  `a56fe9d` adds `splice_in_with_inputs` (`:2546`) and `bump_splice_out_fee`
  (`:3130`), exposes `Node::funding_fee_rate` (`src/lib.rs:2424`, returning
  the `ChannelFunding` 12-block estimate at `src/fee_estimator.rs:102`;
  default max negotiated rate 1.5 times it via `max_funding_feerate` at
  `src/fee_estimator.rs:182-185`, overridable via `max_fee_rate`) and
  `Node::max_splice_out_amount` (`src/lib.rs:2937`), returns
  `SpliceContribution` / `SpliceBumpOutcome`, and surfaces typed errors
  (`InsufficientFunds`, `InvalidOutpoint`, `SpliceContributionMismatch`,
  `InvalidFeeRate`, `FailStopped`) alongside `Error::ChannelSplicingFailed`.
- Re-verified on 2026-12-25 at LDK Node `a56fe9d`:
  `build_splice_in_with_all_contribution` (`src/lib.rs:2380-2420`, via
  `splice_in_with_all` at `:2509`) spends confirmed coins minus
  `excluded_outpoints` in full with no change output, and refuses with
  `Error::InsufficientFunds` when value added is below `DUST_LIMIT_SATS` after
  the anchor reserve. The anchor reserve is 0 for peers in
  `trusted_peers_no_reserve` (`total_anchor_channels_reserve_sats`,
  `src/lib.rs:4201-4218`). Its coins come from `list_confirmed_funding_inputs`,
  which skips locked and unconfirmed coins (`src/wallet/mod.rs:3077-3130`).
- LDK charges a splice's initiator the common fields (42 WU,
  `TX_COMMON_FIELDS_WEIGHT`, `lightning/src/ln/interactivetxs.rs:58`), the new
  P2WSH funding output (172 WU) and the input spending the old funding (384 WU
  with its 2-of-2 witness), beside its own inputs (`estimate_transaction_fee`,
  `lightning/src/ln/funding.rs:482-530`; constants at
  `lightning/src/ln/chan_utils.rs:115-150`). LDK Node's on-chain wallet is BIP
  84, P2WPKH (`src/builder.rs:2034-2046` at `a56fe9d`), an input of 272 WU.
  Inference: a single-coin splice-in is 870 WU, about 218 vB, and each further
  coin adds about 68 vB.
- Re-verified on 2026-12-25 at rust-lightning `b050555cf` and LDK Node
  `a56fe9d`: `grind_signatures` is a default feature
  (`lightning/Cargo.toml:34-36`), which LDK Node's dependency keeps
  (`Cargo.toml:85`). It takes 1 WU off each P2WPKH input's witness
  (`lightning/src/util/wallet_utils.rs:215-221`) and off the input spending
  the old funding (`lightning/src/ln/funding.rs:519-526`), so LDK prices a
  single-coin splice-in at 868 WU: 220 sat at 253 sat/kWu, where the 870 WU
  above gives 221 sat.
- lightning-kmp splices in every deeply confirmed coin that is not dust
  (`blockchain/electrum/SwapInManager.kt:38-51`), prices the splice at the
  funding feerate, and refuses it if the fee is over
  `maxRelativeFeeBasisPoints` of the coins or over `maxAbsoluteFee`
  (`io/Peer.kt:1463-1481`, `payment/LiquidityPolicy.kt:29-44`), by default 30%
  and 2,000 sat (`NodeParams.kt:272-276`). A refused splice frees its coins
  for the next try. All under
  `modules/core/src/commonMain/kotlin/fr/acinq/lightning/` at `091a0fa`, read
  2026-12-04.
- mempool.space's block fee-rate history
  (`/api/v1/mining/blocks/fee-rates/1y` and `/3y`, read 2026-12-04) gives,
  per window of eight hours (`1y`) or twelve (`3y`), the average of the
  blocks' median fee rates (`avgFee_50`). That average was at most
  7 sat/vB in every window of the year to 2026-12-04 (99th percentile 4).
  Over the three years from 2023-12-04 its median was 3, its 90th
  percentile 29 and its 95th 57 sat/vB, and it was above 25 sat/vB in
  11.5% of windows and above 50 in 6.1%.
- Re-verified on 2026-12-25 at LDK Node `a56fe9d`: direct on-chain sends take
  an optional rate: `send_to_address`, `send_all_to_address` and `bump_fee_rbf`
  (`src/payment/onchain.rs:344, 381, 455`). Their new address is `new_address`
  (`:186`).
- Re-verified on 2026-12-25 at rust-lightning `b050555cf`: the most a
  splice-out can send keeps the channel at `MIN_CHANNEL_VALUE_SATOSHIS`
  (1,000; `lightning/src/ln/channel.rs:1055`) and a commitment output. On a
  zero-reserve channel it does not hold a reserve back
  (`get_next_splice_out_maximum_sat`,
  `lightning/src/sign/tx_builder.rs:359-482`, the branch at 430-436). A splice
  keeps the channel's zero reserve (`channel.rs:2983-2990`).
- `ChannelDetails::next_outbound_htlc_limit_msat` is "the available
  outbound capacity for sending a single HTLC"
  (`lightning/src/ln/channel_state.rs:431-438`). LDK bounds it by the
  peer's `max_htlc_value_in_flight_msat` less the outbound HTLCs already in
  flight (`lightning/src/sign/tx_builder.rs:797-802`), which the fork
  caps at each funding's value (spec 00, Evidence). LDK's router takes that limit as the
  first hop's exact liquidity (`CandidateRouteHop::effective_capacity`,
  `lightning/src/routing/router.rs:1935-1939`). Inference: no route it
  finds offers an HTLC over it.
- Re-verified on 2026-12-25 at rust-lightning `b050555cf`: that limit is the
  wallet's balance less its outbound HTLCs and the reserve the peer asks of
  it, less any commitment fee it must leave room for, then lowered by the dust
  exposure limit and the peer's in-flight cap, and zero while the peer's
  maximum number of HTLCs is pending
  (`lightning/src/sign/tx_builder.rs:683-835`). With a splice unlocked it is
  the smallest over the fundings (`lightning/src/ln/channel.rs:15261-15282`).
  Inference: with a cap that follows the channel's value, the balance is the
  lower of the two, so the limit is `spendable_msat` or less. The router takes
  what a payment's earlier parts use of a hop, fees included, from that hop's
  limit (`lightning/src/routing/router.rs:3012-3019`, `:3699-3710`).
  Inference: the limit bounds the whole payment, not each part.
- rust-lightning's cooperative close takes the fee from the funder's output
  (`build_closing_transaction`, `channel.rs:8138-8160` at `b050555cf`).
  `closing_complete`, the simple close in which "the node sending
  `closing_complete` ('the closer') pays the fees" (BOLT 3), appears in
  `msgs.rs` and `peer_handler.rs` but in no channel code.
- A splice transaction is version 2 (`lightning/src/ln/interactivetxs.rs:334`
  at `b050555cf`). BIP 431, rule 2: "Any TRUC transaction's unconfirmed
  ancestors must all be TRUC". `validate_splice_init` does not check a floor
  on the initiator's fee rate (read through, `channel.rs:14291-14328`;
  inference from its absence).
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` and rust-lightning
  `b050555cf`: LDK Node raises `Event::SpliceNegotiated`
  (`src/event.rs:501-517`) and `Event::SpliceNegotiationFailed`
  (`src/event.rs:531-554`), carrying an optional `SpliceFailureReason`
  (`:145-182`), `SpliceParameters` (`:241-265`), and
  `user_splice_id: Option<UserSpliceId>` (exposing the per-attempt id to
  callers). LDK Node's `ChannelDetails` (`src/types.rs:496`, field
  `splice_details` at `:689`) exposes `SpliceDetails` (`src/types.rs:696-710`),
  wrapping rust-lightning's `SpliceDetails`
  (`lightning/src/ln/channel_state.rs:545, 756-783`).
- Upstream LDK Node turned `bdk_wallet`'s `WalletEvent`s (`TxConfirmed`,
  `TxUnconfirmed`, `TxReplaced`, `TxDropped`, `ChainTipChanged`; `bdk_wallet`
  `src/wallet/event.rs`) into payment-store updates without raising an `Event`
  to its caller, and ldk-node#448 (draft) proposes `OnchainPaymentReceived`
  and `OnchainPaymentSuccessful`, raised only after `ANTI_REORG_DELAY`
  (inference: too late to start a splice-in on the first confirmation).
  Re-verified on 2026-12-25 at LDK Node `a56fe9d`: `Wallet::apply_update`
  (`src/wallet/mod.rs:850-896`) and `update_payment_store`
  (`src/wallet/mod.rs:1070`) still update the payment store, and when
  `Config::emit_onchain_wallet_synced_events` (`src/config.rs:467`) is set,
  `report_sync` (`src/wallet/mod.rs:390-398`, called at `:879`) emits
  `Event::OnchainWalletSynced` on each sync that changes transactions or the
  chain tip.
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` and rust-lightning
  `b050555cf`: LDK Node's `interactive_funding_figures` skips any splice round
  whose `onchain_payment_fields` move zero wallet funds, such as a splice-out
  to an external address (`src/wallet/mod.rs:4626-4642`; ldk-node#930 notes
  external splice-outs leave no payment record), and
  `get_incremental_sync_request` syncs only the on-chain wallet's revealed
  scripts (`start_sync_with_revealed_spks`, `src/wallet/mod.rs:821-823`).
  `ChannelDetails::confirmations` reports confirmations for the channel's
  current funding only (`lightning/src/ln/channel_state.rs:657`), and
  `ChannelManager::list_channels` returns open channels only
  (`lightning/src/ln/channelmanager.rs:4369-4371`, wrapped by
  `Node::list_channels` at `src/lib.rs:1516-1522`). Inference: BDK never
  observes an external splice-out, and once a later splice locks or the
  channel closes, `ChannelDetails` no longer reports it either. That leaves no
  source for confirmations, conflicts or reorgs unless LDK Node tracks the
  splice-out across later splices and channel closes.
- LDK floors every fee estimate at `FEERATE_FLOOR_SATS_PER_KW`, 253
  (`lightning/src/chain/chaininterface.rs:373-390`, re-verified 2026-12-25 at
  `b050555cf`).
- LDK Node reads its fee estimates once as it starts (`initialize_wallets`,
  `src/chain/mod.rs:349-375`, fee update at `:359`), then again on each tick
  of its background sync loop's fee interval (`src/chain/mod.rs:464-471,
  494-496`), every `fee_rate_cache_update_interval_secs`: 600 by default
  (`DEFAULT_FEE_RATE_CACHE_UPDATE_INTERVAL_SECS`, `src/config.rs:32, 701,
  718-728`), which Tender leaves unset (`esplora_sync_config`,
  `crates/node/src/lib.rs:290`). Re-verified on 2026-12-25 at LDK Node
  `a56fe9d`.
- LDK Node applies a sync's update to the wallet (`Wallet::apply_update`,
  `src/wallet/mod.rs:850-872`) before it queues the sync's
  `OnchainWalletSynced` event (`report_sync`, called at `:879`, defined at
  `:390-398`), so the wallet's unspent outputs show the sync before its event
  is handled. Re-verified on 2026-12-25 at LDK Node `a56fe9d`.
- A channel the client opens is accepted by the LSP's LDK Node
  (`OpenChannelRequest`, `src/event.rs:2309-2445`), at zero confirmations only
  through its `TrustedChannelFeatures::ZeroConf` path (`:2409-2417`). The LSPS2
  splice settings apply only to LSPS2 client channels
  (`apply_channel_splice_settings`, `src/liquidity/service/lsps2.rs:228-250`,
  formerly `apply_channel_splice_min_depths`). LDK Server keeps an
  `anchor_per_channel_reserve_sats` for each anchor channel
  (`ldk-server/src/util/config.rs:84`). Re-verified on 2026-12-25 at LSP's LDK
  Node `8902f23` and LDK Server `3c4a656`.
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` (originally added at
  `2f5f198` on branch `wallet-0.3`): upstream does not expose a UTXO listing,
  a per-txid status with confirmed conflicts for non-funding sends
  (`fail_funding_payment_lost_to_conflict` handles only funding records,
  `ldk-node#1078`; `bump_fee_rbf` keeps the original `PaymentId`), or a
  maximum direct-send query. The fork adds three methods on `OnchainPayment`
  (and UniFFI):
  - `list_unspent` (`src/payment/onchain.rs:194`, `UnspentOutput` at `:106`,
    `Wallet::list_unspent` at `src/wallet/mod.rs:2989`), returning each
    unspent output's `OutPoint`, value in satoshis, `ConfirmationStatus` and
    `is_locked`;
  - `tx_status` (`src/payment/onchain.rs:205`, `OnchainTxStatus` at `:124`,
    `Wallet::tx_status` at `src/wallet/mod.rs:3015`), returning
    `Unconfirmed`, `Confirmed { height, block_hash, confirmations }` or
    `Conflicted { by, height }` (including conflicts on unconfirmed
    ancestors) from the BDK transaction graph;
  - `max_send_amount` (`src/payment/onchain.rs:418`, `Wallet::max_send_amount`
    at `src/wallet/mod.rs:2926`), returning the satoshis `send_all_to_address`
    would send to an address for the given `retain_reserves` and `fee_rate`
    without modifying wallet state.
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` (originally added at
  `cc477bc`): `OnchainPayment::send_to_address`, `send_all_to_address` and
  `max_send_amount` take a trailing `min_confirmations: Option<u32>`
  (`src/payment/onchain.rs:344, 381, 418`; `prepare_*` variants at
  `:222, 252, 288`), forwarded to `bdk_wallet`'s
  `TxBuilder::exclude_below_confirmations` (`src/wallet/mod.rs:2828, 3268,
  4028`; `Some(1)` excludes unconfirmed outputs; `None`/`Some(0)` preserves
  upstream behavior).
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` and rust-lightning
  `b050555cf`: `Wallet::send_to_address` (`src/wallet/mod.rs:4193-4246`,
  wrapped by `OnchainPayment::send_to_address_inner` / `send_to_address` at
  `src/payment/onchain.rs:171-180, 344-360`) and `Wallet::bump_fee_rbf`
  (`src/wallet/mod.rs:5948-5982`, broadcast at `:5977`) sign the transaction,
  persist BDK's changeset and payment store, and immediately call
  `self.broadcaster.broadcast(tx)` before returning `Txid` to the caller,
  without a caller-supplied operation ID. `KVStore::write`
  (`lightning/src/util/persist.rs:289-310`) orders writes per key without a
  compare-and-swap primitive, so LDK Node serializes read-modify-write
  transitions under a mutation lock (`DataStore::mutate_with`,
  `src/data_store.rs:495-512`). Tender requires equivalent per-`id`
  serialization on `onchain_payments/<id>`.
- Re-verified on 2026-12-25 at LDK Node `a56fe9d`:
  `build_splice_in_with_all_contribution` refuses a splice-in with
  `Error::InsufficientFunds` when
  `contribution.value_added().to_sat() < DUST_LIMIT_SATS`
  (`src/lib.rs:2400-2409`), where `DUST_LIMIT_SATS` is `546`
  (`src/wallet/mod.rs:160`).
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` (originally added at
  `c99d02a`) and rust-lightning `b050555cf`:
  - `Node::splice_in_with_inputs` (`src/lib.rs:2546`) splices in the exact
    `OutPoint`s the caller names with no change output, resolving them via
    `Wallet::confirmed_funding_inputs_for` (`src/wallet/mod.rs:3135`),
    verifying an optional `ExpectedSpliceInContribution`
    (`src/types.rs:725`, `total_input_sats` and `max_fee_sats`, alongside
    the resolved fee rate and empty change outputs) in
    `splice_in_manual_inputs_contribution` (`src/lib.rs:2270-2354`) before
    locking inputs or calling LDK (refusing with
    `NodeError::SpliceContributionMismatch` at `src/error.rs:165` without
    locking any coins), and locking them atomically via
    `Wallet::lock_unreserved_outpoints` (`src/wallet/mod.rs:2652`), failing
    with `NodeError::InvalidOutpoint` (`src/error.rs:163`) if the list is
    empty, has duplicates, or names an unknown, unconfirmed, immature
    coinbase, or locked coin.
  - `Event::SpliceDiscarded` (`src/event.rs:598`, variant 249 at `:716`;
    `SpliceDiscardReason` at `src/event.rs:748`: `Abandoned`,
    `ChannelClosed`, `Conflicted`, `Superseded`) is emitted when LDK Node
    fails or drops a negotiated or signed splice round with a local
    contribution. On an open channel's `DiscardFunding`
    (`resolve_open_channel_discard_funding`, `src/event.rs:1722`, called at
    `:3712`), `Abandoned` is emitted only for `FundingInfo::Tx` and
    `FundingInfo::OutPoint`, not `FundingInfo::Contribution`, because
    rust-lightning queues `DiscardFunding(Contribution)` before
    `SpliceNegotiationFailed`
    (`lightning/src/ln/channelmanager.rs:3772-3787`) so emitting `Abandoned`
    there would shadow the negotiation failure reason. It carries
    `channel_id`, optional `txid`, `reason`, and optional `user_splice_id`
    (persisted on `FundingTxCandidate` at fork TLV `1_000_001`,
    `src/wallet/payment_tracker.rs:48`).
  - `Node::splice_request_pending` (`src/lib.rs:2576`, callable before
    `Node::start`) forwards to `ChannelManager::splice_request_pending`
    (`lightning/src/ln/channelmanager.rs:5514`), returning true while a
    `user_splice_id` is live in channel state or still has a `ChannelReady`
    or `SpliceNegotiationFailed` event pending inside `ChannelManager`.
- Re-verified on 2026-12-25 at rust-lightning `b050555cf` and LDK Node
  `a56fe9d` (originally added at `9eddac4ff` / `e8d139d`):
  - `UnspentOutput::is_internal` (`src/payment/onchain.rs:117`, populated in
    `Wallet::list_unspent` at `src/wallet/mod.rs:3003`) reports whether the
    output belongs to BDK's `KeychainKind::Internal` (BDK send change via
    the internal change descriptor at `src/builder.rs:2040, 2056`,
    `WalletSource::get_change_script` at `src/wallet/mod.rs:6363`, and
    `OutputSweeper` sweeps via `ChangeDestinationSource::get_change_destination_script`
    at `src/wallet/mod.rs:6556`) rather than `KeychainKind::External`
    (`new_address`, cooperative close shutdown scripts, and direct claims).
  - `Event::OnchainWalletSynced` (`src/event.rs:568`, variant 253 at `:706`)
    carries `txs: Vec<OnchainSyncedTx>` (optional odd TLV field `5` at `:709`,
    `OnchainSyncedTx` at `src/event.rs:728`: `txid`, `direction`, and
    `tx_type: Option<TransactionType>`), populated directly from
    `Wallet::update_payment_store` before queueing the sync event so
    callers distinguish external deposits (`Inbound` with `tx_type: None`)
    from wallet-built sends (`Outbound`), close payouts, claims, and sweeps
    without scanning `list_payments` or losing RBF-replaced transactions
    that settle and leave the payment tracker in the same sync.
  - `BroadcastPackage::channel_tx_facts` (`src/tx_broadcaster.rs:36`) and
    `Wallet::record_broadcast_facts` (`src/wallet/mod.rs:460`), called by
    `ChainSource::continuously_process_broadcast_queue` (`src/chain/mod.rs:659`)
    before network broadcast, record LDK's broadcast `TransactionType` as
    `self_role` facts so monitor claims paying the external destination
    script are classified as `Some(TransactionType::Claim { .. })` on first
    sync rather than waiting for `SpendableOutputs` after `ANTI_REORG_DELAY`.
    In rust-lightning `b050555cf`, `BumpTransactionEventHandler::handle_htlc_resolution`
    (`lightning/src/events/bump_transaction/mod.rs:793`) tags anchor HTLC
    resolutions as `Claim` and `OnchainTxHandler::transaction_type`
    (`lightning/src/chain/onchaintx.rs:493`, used at `:541, 934, 1152, 1259`)
    tags `HolderFundingOutput` broadcasts as `UnilateralClose`, so LDK Node
    maps every broadcast tag directly except `Funding` (which LDK reuses on
    0-conf splice rebroadcasts per `chaininterface.rs:37-42`).
  - `InboundHTLCStateDetails::AwaitingCommitmentToRemoveFulfill`
    (`rust-lightning` `b050555cf` `lightning/src/ln/channel_state.rs:57`,
    upgradable TLV tag `253` at `:75`; `get_pending_inbound_htlc_details` at
    `lightning/src/ln/channel.rs:6668`) separates holding-cell `ClaimHTLC`
    entries (whose `htlc.state` remains `Committed` and which
    `get_next_commitment_projection` at `channel.rs:5767-5780` excludes from
    `outbound_capacity_msat`) from `InboundHTLCState::LocalRemoved(Fulfill)`
    (`AwaitingRemoteRevokeToRemoveFulfill`, already added to
    `outbound_capacity_msat` at `channel.rs:5736, 5741-5743, 5782-5785`).
    Because `ChainMonitor::new_async_beta` (`src/builder.rs:2356`,
    `deferred = true`) flushes `PendingMonitorOp::Update` only after
    `ChannelManager` persistence completes
    (`lightning-background-processor/src/lib.rs:1149`), reading open-channel
    `spendable_msat` and `incoming_payment` from the same `ChannelDetails`
    snapshot avoids the monitor-vs-manager double-count window.
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` and bdk `1028b3f` (originally
  added at `f8cb7a8`):
  - `ChainSource::continuously_process_broadcast_queue` hands the txids the
    chain source accepted to `Wallet::queue_broadcast_rounds`
    (`src/chain/mod.rs:642-678`, `src/wallet/mod.rs:490`). One task applies
    each in broadcast order as unconfirmed, if it spends a locked outpoint,
    is not yet in the wallet's graph, and is the latest round of a funding
    payment whose `channel_tx_facts` carry this node's share
    (`apply_broadcast_rounds`, `is_latest_own_funding_round`,
    `src/wallet/mod.rs:532, 593`). A splice's inputs so leave `list_unspent`
    when that task applies it, not at the next on-chain sync. The task waits
    for the wallet's persister, which a sync holds while it applies its
    update (`src/wallet/mod.rs:853`), and `ChannelReady` does
    not wait for the task (`src/event.rs:3399-3465`). A splice locked
    at zero confirmations can so lock before its round is applied. The
    wallet's splices lock at one (`outbound_splice_min_depth`,
    `crates/node/src/lib.rs:267`), which the task is expected to precede
    (inference: nothing in the cited code orders the two, so a lock that
    wins anyway is handled as the next bullet says).
  - Until an on-chain sync reports such a round, in the mempool or by its
    confirmation, `create_funding_transaction`, `build_drain_psbt`,
    `build_and_sign_send_tx` and `prepare_bump_fee_rbf` mark its unconfirmed
    outputs unspendable (`unreported_round_outputs` callers at
    `src/wallet/mod.rs:2361, 2821, 3220, 4011`). The balance still counts
    them. A restart rebuilds that set from the facts of the wallet's
    unconfirmed transactions (`unreported_rounds_at_start`,
    `src/wallet/mod.rs:311`, called at `src/builder.rs:2256`).
  - An Esplora sync from a backend that has not seen the round yet, such as
    a load-balanced Esplora whose replicas lag, still evicts it: bdk_esplora
    evicts every expected txid missing from a script's history
    (`crates/esplora/src/async_ext.rs:448-480` at bdk `1028b3f`). Its inputs
    are then listed again, still locked (Failure Modes).
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` and rust-lightning
  `b050555cf` (originally added at `a120285`):
  - The wallet records who holds each lock it takes for LDK in one store
    key, `input_owners`: a splice's reservation, a signed splice round, a
    channel open it built, or a locked coin whose reason was lost (`Owner`,
    `src/wallet/input_owners.rs:68`). An owner of the first three retires
    once its transaction or a spend of one of its coins is 6 blocks deep, or
    once LDK and the channel's monitor show its round can no longer confirm.
    One whose reason was lost (`Unattributed`) retires only on the spend
    (`retires`, `src/wallet/input_owners.rs:489`). The coin is unlocked once
    no owner lists it. Sync's unlock on a confirmed spend skips owned coins
    (`unlock_confirmed_spends`, `src/wallet/mod.rs:994`). The start works on
    the owners the build read, locks every owned coin again and adopts every
    negotiated splice candidate as a round (`sweep_locks_at_start`,
    `src/wallet/owned_locks.rs:668`).
  - A splice that locks before its round is applied leaves the round to
    apply if it is still its payment's latest: the lock records the
    promotion and keeps the payment's tracker entry (unit test
    `a_round_that_locks_before_it_is_applied_is_applied_after`,
    `src/wallet/mod.rs:16819`).
  - The owners write, the lock write after it and the flush before a
    retirement are armed on the fail-stop cell (`write_owners`,
    `persist_guarded`, `settle_with`, `src/wallet/owned_locks.rs:257, 293,
    306`), as is the marker's write (`mark_owners_written`, `:278`); every
    transition and `begin_selection` (`src/wallet/owned_locks.rs:226`)
    refuses once it is set.
  - `record_signed_round` records the outputs `sign_owned_inputs`
    (`src/wallet/mod.rs:4496`) returned as signed (`src/event.rs:4045`, in
    the `FundingTransactionReadyForSigning` handler), and the start adopts
    every input of a negotiated candidate (`InputOwners::adopt_candidates`,
    `src/wallet/input_owners.rs:431`).
  - `InputOwners::sign` (`src/wallet/input_owners.rs:289`) checks every
    input against the other owners before it accepts a round already on
    record, and refuses one recorded for another channel or previous
    funding (`SignRefusal::RecordedOtherwise`, `:173`). A coin held for an
    unknown reason is signed only for a round with the same previous funding
    as a round on record that spends it.
  - `sample_monitor` (`src/wallet/input_owners.rs:805`) reads
    `get_funding_txo`, `get_outputs_to_watch`, then
    `get_funding_txo` again, which take the monitor's lock separately
    (rust-lightning `b050555cf`, `chain/channelmonitor.rs:2151, 2177-2180`),
    and treats a moved funding as no monitor.
  - `Node::stop` aborts the cancellable background tasks
    (`StopSequence::run`, `src/lib.rs:3956`), each of which races a
    cancellation token, polled first, against its future
    (`src/runtime.rs:141-149`), so the abort drops the future at its
    current await. The broadcast loop, which records an open's broadcast
    attempt (`src/lib.rs:810-812`, `src/chain/mod.rs:660`), and the LSPS2
    buy loop, which reserves a splice's inputs and releases or reconciles
    them when LDK refuses the contribution (`src/lib.rs:1009-1027`,
    `src/liquidity/service/lsps2.rs:1602-1625`), are spawned cancellable.
    A `FailStopGuard` dropped while armed sets the cell with `Cancelled`
    (`src/fail_stop.rs:325-332`), and `Node::start` refuses once the cell
    is set (`src/lib.rs:335-338`).
  - The build reads the record and its marker, `input_owners_written`
    (`InputOwnersStore::read`, `src/wallet/input_owners.rs:914`). A missing
    key and the store's `InvalidData`, which `VssStore` gives for a value it
    cannot parse or decrypt (`src/io/vss_store.rs:575-589`), are answers
    about the value; any other error fails the build with `ReadFailed`
    (`src/wallet/input_owners.rs:922-940`, `src/builder.rs:2265-2269`).
  - A record that does not decode, or is missing beside its marker, is
    rebuilt with one `Unattributed` owner for each coin BDK has locked
    (`resolve_read`, `src/wallet/input_owners.rs:885`). `Owner` is not
    upgradable, so an unknown variant fails the decode. The start sweep
    writes the record, even an empty one, and after it the marker
    (`src/wallet/owned_locks.rs:698-712`). A record missing without its
    marker reads as never written: the sweep unlocks a coin that no owner,
    unnegotiated candidate or recorded funding holds (`plan_sweep`,
    `src/wallet/input_owners.rs:675`). Inference: that includes the coin of
    a promoted splice that has yet to confirm, whose inputs LDK no longer
    lists.
  - `Node::input_owners_report` (`src/lib.rs:1124`) returns why this build
    rebuilt the record, `None` if it did not, and the coins whose only owner
    is an `Unattributed` (`InputOwners::held`,
    `src/wallet/input_owners.rs:189`), which every later session reports
    from the record. It leaves out a coin that a round on record spends.
  - The coin selection that pays a force-close's fees lists locked confirmed
    coins (`src/wallet/mod.rs:4381-4393`), held ones among them.
- Read on 2026-12-23 at the upstream-PR branch `6f0b302`: it reads a record
  that does not decode as it reads a failed store read
  (`src/wallet/input_owners.rs:671-686`, `src/builder.rs:2017-2020`), and
  rebuilds neither.
- Re-verified on 2026-12-25 at rust-lightning `b050555cf`
  (`lightning/src/util/sweep.rs`), which carries upstream PR #5181
  (git.rust-bitcoin.org, open) without its last commit:
  - The sweeper handles one output or batch per run, at most once per block
    height (`:535`, `:587`), at the `OutputSpendingFee` estimate and no less
    than 253 sat/kW (`:520-523`). The background processor runs it every
    30 s (`lightning-background-processor/src/lib.rs:174`), and LDK Node
    asks for that estimate at 12 blocks (`src/fee_estimator.rs:111` at
    `a56fe9d`). LDK Node clamps every estimate to at most 500,000 sat/kW,
    2,000 sat/vB, "roughly twice the highest estimates seen on mainnet, so it
    should never bind in practice" (`:17-22`, `:79-85`).
  - It rebroadcasts a pending batch's transaction unchanged until a
    replacement pays the old fee plus 253 sat/kW for its own weight, at a
    strictly higher fee rate (`:835-846`, `:868-882`).
  - It records a spend as the output's latest (`:622`) before handing it to
    the broadcaster, whose `broadcast_transactions` returns nothing
    (`:636-637`). Any confirmed transaction spending the output marks it
    confirmed (`:98-102`, `:886-897`). LDK Node reports that latest spend's
    txid as a pending sweep's `latest_spending_txid`
    (`src/balance.rs:373, :389` at `a56fe9d`).
  - A new output worth no more than its own input fee is not selected
    (`:540-546`). A new batch that cannot pay its fee and a non-dust output
    returns no transaction (`:847-853`), but by then the outputs were
    rotated and the state marked for writing (`:587-588`). An output left
    with a spend whose other inputs confirmed elsewhere loses that spend
    (`:769-770`) and, if worth no more than its fee, is skipped
    (`:777-779`). It is selected again on every run, since only a new spend
    moves its broadcast height.
  - A replacement keeps every input of its batch, with no check of each
    input's worth (`:787-789`). Upstream's commit refuses to bump a batch
    holding an input worth no more than its fee; the fork's `b050555cf`
    removes that refusal.
  - Up to `9eddac4ff`, the sweeper built a new transaction for every pending
    output at each new height, at the current estimate, with none of these
    checks. bitcoind refused a node's respend with "insufficient fee,
    rejecting replacement" that way in LDK Node's `tests/reorg_test.rs:266`
    at `f8cb7a8`, and the test waited on its txid.
- Relay rules for a replacement, read on 2026-12-23. BIP 125, Implementation
  Details: rule 3, "The replacement transaction pays an absolute fee of at
  least the sum paid by the original transactions", and rule 4, "The
  replacement transaction must also pay for its own bandwidth at or above
  the rate set by the node's minimum relay fee setting." At Bitcoin Core
  v32.2 (`361336edc`), `doc/policy/mempool-replacements.md` counts the
  replaced transaction's in-mempool descendants among the originals, and
  rule 4 uses the node's configurable `-incrementalrelayfee`. A transaction
  under the mempool's current minimum is refused with "mempool min fee not
  met" (`src/validation.cpp:704-707`).
- Re-verified on 2026-12-25 at rust-lightning `b050555cf` (paths under
  `lightning/src/`) and LDK Node `a56fe9d` (paths under `src/`):
  - The monitor reports the wallet's output of its own confirmed commitment
    as `ClaimableAwaitingConfirmations` with source `HolderForceClosed`
    (`chain/channelmonitor.rs:3055-3064`), until the commitment's height
    plus the larger of 6 and `to_self_delay`, less one (`:530-549`). At that
    height it drops the entry and queues `SpendableOutputs` (`:6131-6137`).
    With no claim pending, a new block writes a node's few monitors to disk
    only one block in five each (`chain/chainmonitor.rs:572-581`), while the
    sweeper is written as it takes the output (`util/sweep.rs:435-480`).
  - LDK Node hands that event's outputs to the sweeper as it handles it,
    leaving out those that already pay the on-chain wallet
    (`src/event.rs:2984-3002`). `list_balances` reads the monitors, then the
    sweeper (`src/lib.rs:3576-3621`), so an output released between the two
    is in both.
  - The wallet's commitment goes out with a child its on-chain coins pay for
    (spec 00, Evidence). Seen on the harness on 2026-12-23 at LDK Node
    `5bad9b7`: with the LSP stopped, a payment past its expiry and a
    confirmed deposit of 50,000 sat, both reached bitcoind's mempool through
    the Esplora server. Once they confirmed, LDK reported the wallet's output
    as released 143 blocks above that block, for a `to_self_delay` of 144.
  - The sweeper builds its first spend on a 30 s timer
    (`lightning-background-processor/src/lib.rs:174, 1294-1299`), or as LDK
    Node's `sync_wallets` ends (`src/lib.rs:3386`). Once it has built one,
    the output's status never returns to `PendingInitialBroadcast`
    (`util/sweep.rs:150-250`), the one LDK Node reports as
    `PendingBroadcast` (`src/balance.rs:361-365`). It tracks a sweep until
    4,038 blocks after it confirms (`PRUNE_DELAY_BLOCKS`,
    `util/sweep.rs:52`), whoever's transaction spent the output (`:886-900`).
  - LDK Node's `OnchainPayment::tx_status` answers from the on-chain wallet's
    own chain and transactions, spent ones included, and with nothing for a
    transaction it has no record of (`src/wallet/mod.rs:3015`).
  - The LSP funds the channel, so it proposes the closing fee and the wallet
    answers with a signature (`ln/channel.rs:12255-12263`), after which the
    LSP can broadcast. A disconnect before the LSP's last `closing_signed`
    clears what the wallet remembers of it (`:10428-10434`), and the channel
    is listed as `ResolvingHTLCs` with none left to resolve (`:1693-1697`,
    `:11695-11699`), while the on-chain wallet can already list the payout.
    Traced in the source, not reproduced.
  - `outbound_capacity_msat` counts the wallet's payments as the LSP's next
    commitment has them (`ln/channel.rs:6799-6812`): one queued or offered is
    out of it at once, and one the LSP failed stays out until the LSP commits
    to its removal (`:5746-5785`). LDK reports the payment as
    `AwaitingRemoteRevokeToAdd` or `Committed` for that whole time, and as
    `AwaitingRemoteRevokeToRemoveFailure` from when the capacity has it back
    (`:461-488`, `:6750-6778`).
  - `PaymentSent` is raised at the first part fulfilled, while others can
    remain in flight (`ln/outbound_payment.rs:2452-2474`).
  - LDK Node retries a payment for 10 s (`src/config.rs:41, 453-455`), and
    records it as pending before it hands it to LDK
    (`src/payment/bolt11.rs:176`, `send_internal`).
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` (and LSP `8902f23`) and
  rust-lightning `b050555cf` (paths under `lightning/src/` unless
  `src/liquidity`): a payment the LSP holds for a buy nears its own expiry
  long before the quote's `valid_until`, 48 h (`LSPS2_GETINFO_REQUEST_EXPIRY`,
  `src/liquidity/service/lsps2.rs:48`).
  - A bought invoice asks for a final CLTV delta of 44 and registers its
    payment with the same 44 (`src/liquidity/client/lsps2/mod.rs:54`, 1280,
    1294, 1319). An invoice LDK makes itself asks for 3 more than it
    registers (`ln/channelmanager.rs:15420-15427`).
  - The wallet fails an HTLC whose `cltv_expiry` is below its tip plus 44
    (`ln/channelmanager.rs:9381-9389`). One sent at height H with nothing
    added expires at H + 44, so the wallet takes it only until the next
    block, and each block the payer adds buys one more.
  - The LSP fails a held HTLC back once its tip reaches the outgoing
    `cltv_expiry` less `HTLC_FAIL_BACK_BUFFER`, 39
    (`ln/channelmanager.rs:17543`, `chain/channelmonitor.rs:326`, 339, 372).
  - Inference: a splice needs a block to lock, so a payment with nothing
    added never outlasts a wait for one.
  - LDK takes a payment up to 2 hours after its invoice's expiry
    (`ln/inbound_payment.rs:271-279`).
- Re-verified on 2026-12-25 at bdk `1028b3f`: a transaction counts as seen in
  the mempool only while its last-seen time is later than its last eviction
  (`crates/chain/src/tx_graph.rs:1215-1228`). A sync dates both by its
  start, in whole seconds (`crates/core/src/spk_client.rs:296`), so one
  that reports an evicted splice in the second it was evicted leaves it
  evicted.
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` (originally added at
  `0624eff`):
  - `Node::splice_out_rounds(user_splice_ids)` (`src/lib.rs:3310`) returns a
    `SpliceOutRound` (`txid`, `status`, `state`, `src/splice_watch.rs:72`) for
    each round recorded under any of the ids. A round is a transaction the node
    was asked to sign for the splice-out: a first version, a fee bump, or a
    version the counterparty started. At `0624eff` a txid kept every id it was
    built under; at `a56fe9d` it belongs to the last request it was signed for
    (next bullet).
  - `state` is the first that holds (`src/splice_watch.rs:114-132`): `Signed`
    for a confirmed round. `Dead` for one whose funding another transaction
    spent `ANTI_REORG_DELAY` deep. `Signed` if a channel monitor watches it,
    as our signatures may then have left. `Undecided` if LDK's channel still
    tracks it. `Dead` if a monitor is on the funding it spends and does not
    watch it. Else `Undecided`, a missing monitor included.
  - It reads the watch under one lock, then the channel manager, then the
    monitors (`read_rounds`, `src/splice_watch.rs:142-158`). In another order
    a round recorded, or signed and closed, between two reads would look
    dead.
  - Its documented conditions (`src/lib.rs:3278-3309`): pass the ids of all
    attempts at one payment in one call, so that a round and the one that
    beat it are in one answer. A round is recorded before LDK gets our
    signatures, so none can have left for a splice-out without rounds,
    though LDK may still be negotiating it (`splice_request_pending`).
    `Dead`, or no round, may rest on a close or an abort LDK has yet to
    persist, and a crash then brings the round back: another splice-out is
    safe, paying any other way only once a spend of the round's funding is
    `ANTI_REORG_DELAY` deep. Rounds recorded without ids are not returned,
    nor is a wallet-funded fee bump of a splice-out to the wallet's own
    address that leaves a surplus in the channel, if another splice locked
    before it was negotiated. It may be called before `Node::start`.
  - Rounds come in the order they were recorded, those with a spend
    `ANTI_REORG_DELAY` deep after all others (`State::rounds`,
    `src/splice_watch.rs:466`). Such a watch is taken out of the live ones,
    and no later block or reorg changes it (`split_settled`, `State::settle`,
    `src/splice_watch.rs:368, 475`).
  - The ids are at odd TLV `1_000_001` of the watch
    (`src/splice_watch.rs:190`). The commit that adds them (`3c7775c`) states
    that an older version drops them when it writes the record again, so a
    rollback during a payment loses the answer.
  - With the event on, `SpliceTxStatusChanged` is raised again for each
    beaten version when the winning spend reaches `ANTI_REORG_DELAY`, though
    `splice_tx_status` then reads as before (`changes_seen`,
    `src/splice_watch.rs:269-289`). An event that could not be queued is
    raised by the next update (`src/splice_watch.rs:640-700`).
  - A splice-out that does not spend the funding LDK reports for its channel
    is cancelled before its signatures reach LDK
    (`src/event.rs:4138-4152`). A contribution paying a script that is not
    the wallet's counts as a splice-out (`round_to_follow`,
    `src/splice_watch.rs:414`).
  - `splice_out_max` and `max_splice_out_amount` return
    `InsufficientFunds` when the balance cannot cover the fee and a non-dust
    output (`src/lib.rs:2916-2919`).
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` and rust-lightning
  `b050555cf` (originally added at `66690f5`):
  - `Node::splice_request_pending(user_splice_id)` (`src/lib.rs:2576`) asks
    `ChannelManager` about the channel of every monitor the node holds, so it
    also covers a closed channel until LDK archives its monitor, at least
    4,032 blocks after all the channel's funds are first seen settled on
    chain. One id can have several contributions, and a fee bump can outlive
    the splice-out it bumps: it then still pays.
  - A `SpliceNegotiationFailed` is replayed once, so that LDK offers it again
    only after writing the channel manager with it (`replay_until_saved`,
    `src/event.rs:1298`). Until handled, `splice_request_pending` stays true,
    and every later event waits behind it. `ChannelClosed` and
    `SpliceDiscarded` are not held back. A saved failure does not tell whether
    the round can confirm: LDK also reports a round as failed whose
    signatures may have left. A close queues `SpliceNegotiated`, not a
    failure, for a round whose signatures can leave (rust-lightning
    `b050555cf`, `ln/channel.rs:7917-7933`, `ln/channelmanager.rs:4903-4918`),
    and `splice_request_pending` does not match that event
    (`ln/channelmanager.rs:5534-5556`).
  - After a fail-stop every splice and fee bump returns `FailStopped`, checked
    again under the mutex that hands LDK the contribution (`begin_hand_over`,
    `src/wallet/owned_locks.rs:206`) and after the write before signing. LDK
    can still take a contribution if the cause is set just after the check.
    The node signs nothing more in that session, and a splice already waiting
    for its signatures goes on in the next build.
  - A splice-out's round belongs to the last request it was signed for, which
    replaces `0624eff`'s keeping of every id: if LDK drops a splice-out and a
    later one builds the same transaction, only the later id returns it
    (`src/lib.rs:3285-3287`). The stored format is unchanged. A round is
    signed only while LDK lists it under the id being recorded, and the node
    hands LDK no other contribution between that and the signatures
    (`watch_splice_out`, `src/event.rs:1196`). One LDK already has can still
    take the round's place. The record then names another id of the same
    payment, except for two splice-outs asked for at the same time
    (`src/wallet/owned_locks.rs:197-205`, commit `7f5351c`).
  - `splice_out_rounds`' documented condition for paying the recipient another
    way is now that LDK has persisted the failure, which
    `SpliceNegotiationFailed` tells, or that a spend of the round's funding is
    `ANTI_REORG_DELAY` deep (`src/lib.rs:3299-3301`).
- Re-verified on 2026-12-25 at LDK Node `a56fe9d` (originally added at
  `815c1c3`):
  - `OnchainPayment::{prepare_send_to_address, prepare_send_all_to_address,
    prepared_onchain_tx, broadcast_prepared_onchain_tx, best_block_height}`
    (`src/payment/onchain.rs:210, 222, 252, 312, 324`) implement
    prepare-persist-broadcast for direct on-chain sends keyed by
    `OnchainOperationId { payment_id, version }` in the `prepared_onchain_txs`
    namespace (`src/io/mod.rs:47`, `src/wallet/prepared_tx.rs`, fork-private TLVs
    `1_000_002+` and enum tags `253+`).
  - `prepare_send_to_address` and `prepare_send_all_to_address` (draining
    without anchor reserves) select inputs and sign the transaction, then
    persist `PreparedOnchainTxRecord` armed with
    `FailStopOperation::PreparedOnchainTxWrite` before applying the
    transaction to BDK or persisting its changeset, then apply the transaction
    to BDK and ensure both `payments/<pid>` and `pending_payments/<pid>` exist
    under one `FailStopOperation::PreparedOnchainTxPersist` guard. Persisting
    the prepared record and payment entries commits the send: a later
    chain-tip update can rebroadcast it, and it cannot be cancelled.
    Re-calling with the same `op_id` and matching normalized request
    (`Option<FeeRate>` compared, not the moving estimate) is idempotent;
    changed parameters return `Error::PreparedOnchainTxMismatch`, explicit
    rates below 253 sat/kWu fail with `Error::InvalidFeeRate`, and undecodable
    records return `Error::CorruptPreparedOnchainTx` distinct from
    `Error::PersistenceFailed`.
  - `prepared_onchain_tx` is callable before `Node::start` and after a
    fail-stop. `broadcast_prepared_onchain_tx` is callable before
    `Node::start` for startup recovery, re-applies missing/evicted
    transactions subject to `restore_evicted_sends`'s conflict and
    missing-parent checks (inserting raw transactions without `seen_ats` when
    conflicted), and when the transaction is neither confirmed, conflicted,
    nor blocked by a conflict or missing parent, ensures payment/tracker
    records exist and queues broadcast (otherwise it skips writing payment
    records and broadcasting, returning
    `Ok(PreparedBroadcastOutcome::Skipped { txid })` at `a56fe9d`, superseding
    `815c1c3`'s `Ok(txid)`; next bullet). Both `send_to_address` and
    `bump_fee_rbf` re-check `fail_stop.admit()` under the `persister` lock.
- Read on 2026-12-25 at LDK Node `a56fe9d`:
  - `DirectBumpOutcome` (`src/payment/onchain.rs:52-65`),
    `PreparedBroadcastOutcome` (`src/payment/onchain.rs:70-82`), and
    `SpliceBumpOutcome` (`src/payment/onchain.rs:89-101`), re-exported at
    `src/payment/mod.rs:42-43` and `src/lib.rs:202-203`.
  - `OnchainPayment::prepare_bump_fee_rbf` (`src/payment/onchain.rs:288-307`;
    `Wallet::prepare_bump_fee_rbf` at `src/wallet/mod.rs:3816-4159`): persists
    `PreparedSendKind::BumpRbf { replaces_txids }` at fork-private enum tag
    `255` (`src/wallet/prepared_tx.rs:54, 63-65`; empty `replaces_txids`
    rejected at `:131-136`) in the existing `prepared_onchain_txs` KV namespace
    under `FailStopOperation::PreparedOnchainTxWrite`
    (`src/wallet/mod.rs:4141-4154`) before calling `ensure_prepared_tx_applied`
    (`src/wallet/mod.rs:4156-4157`) without broadcasting. Repeating a call with
    the same `op_id` and matching parameters re-applies the stored record and
    returns its summary, while mismatched parameters fail with
    `Error::PreparedOnchainTxMismatch` (`src/wallet/mod.rs:3846-3857`).
    Validates ownership,
    channel safety, no confirmed replaced transaction, no in-view descendant or
    locked output, and that every `replaces_txids` entry in the graph conflicts
    with the target (`src/wallet/mod.rs:3861-3928, 3948-3998`); checks
    `FEERATE_FLOOR_SATS_PER_KW` (`:3828-3831`), `u32` sat/kWu bounds
    (`:3832-3834`), `old_fee_rate + FeeRate::BROADCAST_MIN` (`:4000-4009`),
    anchor reserve (`:4055-4071`), and BIP 125 Rules 3 & 4 absolute fee
    increase on the signed replacement weight (`:4114-4124`); maps
    `CreateTxError::CoinSelection` to `Error::InsufficientFunds` (`:4040-4042`,
    and in `Wallet::bump_fee_rbf` at `src/wallet/mod.rs:5827, 5832`) and
    `ExtractTxError::AbsurdFeeRate` to `Error::InvalidFeeRate` (`:4107`).
  - `OnchainPayment::broadcast_prepared_onchain_tx`
    (`src/payment/onchain.rs:324-329`; `Wallet::broadcast_prepared_onchain_tx`
    at `src/wallet/mod.rs:4168-4191`): returns
    `Result<PreparedBroadcastOutcome, Error>` (`Broadcast { txid }` when
    `ensure_prepared_tx_applied` returns `Ok(true)`, else `Skipped { txid }`).
    In `ensure_prepared_tx_applied` (`src/wallet/mod.rs:3378-3614`), `BumpRbf`
    allows displacing only unconfirmed txids in `replaces_txids` with no
    in-view descendant or locked output when no replaced txid has confirmed
    (`:3393-3433`), and on both `ApplyUnconfirmed` and
    `EnsurePaymentRecordsOnly` preserves the original `PaymentId`, extends
    `conflicting_txids` with every replaced txid, and drops any stray
    `PaymentId(txid)` payment and tracker entry (`:3537-3611`).
  - `Node::bump_splice_out_fee` (`src/lib.rs:3130-3263`, with error mappers
    `map_splice_channel_api_error` at `src/lib.rs:3824-3833` and
    `map_splice_bump_contribution_error` at `src/lib.rs:3835-3862`): checks
    fail-stop, running state, `u32` sat/kWu bounds, active splice candidates
    (`NegotiationInProgress`), no confirmed candidate, pure splice-out prior
    contribution (`inputs().is_empty() && !outputs().is_empty()`), and
    `expected_prior_ids`; builds a channel-only contribution via
    `FundingTemplate::with_prior_contribution(feerate, feerate).build()` with no
    coin selection source (mapping
    `MissingCoinSelectionSource | InvalidSpliceValue` to
    `Error::InsufficientFunds`, `:3222-3235`); hands off via
    `contribute_splice_typed` under `user_splice_id` (`:3242-3262`), mapping
    typed `SpliceContributionError` into
    `SpliceBumpOutcome::{Bumped, FeeRateTooLow, NegotiationInProgress,
    NotBumpable}` or `Error::ChannelSplicingFailed`.
- Re-verified on 2026-12-25 at rust-lightning `b050555cf` and LDK Node `a56fe9d`,
  on a round the LSP starts over the wallet's splice-out:
  - On `tx_init_rbf` the receiver puts its own contribution in the new round:
    the one it has queued, else that of the round before, adjusted to the new
    rate (`tx_init_rbf`, `lightning/src/ln/channel.rs:14640-14760`). It
    refuses the round if its contribution cannot pay that rate. The
    adjustment keeps `user_splice_id` (`at_feerate`,
    `lightning/src/ln/funding.rs:1303-1315`), and every later round carries a
    contribution once one has (`contributions_form_suffix`,
    `channel.rs:3405`). `contribute_only_to_own_splices` does not stop this:
    it applies to splices the wallet has no share in
    (`rbf_would_join_counterparty_splice`, `channel.rs:13757-13763`;
    `test_own_contribution_carried_into_counterparty_rbf_contribute_only_to_own_splices`,
    `splicing_tests.rs:2913`).
  - `SpliceNegotiated` is raised for any round with a local contribution, with
    the id of the contribution in that round (`channel.rs:10164-10179`,
    `channelmanager.rs:13124-13142`). LDK Node passes on the id and
    `new_funding_txo` (`src/event.rs:4196-4265`). The id is local: the LSP's
    own never reaches the wallet.
  - The round's fee and rate are not in the event, only in its candidate in
    `ChannelDetails::splice_details` while LDK lists it
    (`src/types.rs:696-779`). As the receiver, the wallet pays only for its
    own output's weight (`compute_feerate_adjustment`,
    `funding.rs:1187-1300`).
  - The side whose inputs are worth less sends its `tx_signatures` first, and
    the shared input counts as the initiator's (`interactivetxs.rs:403-419`,
    `:1497-1507`). Inference: the LSP sends first in a round the wallet
    starts, and the wallet in one the LSP starts, unless the other side adds
    inputs worth more.
  - `SpliceNegotiated` waits for both sides' `tx_signatures`, or for the
    channel to close (`channel.rs:10124-10179`, `:7911-7935`). A peer that has
    the wallet's and withholds its own can broadcast the round before the
    wallet hears of it. LDK Node follows each round of a splice-out from
    before it signs it (`watch_splice_out`, `src/event.rs:1196-1223`, called
    at `:4118`), so `Node::splice_tx_status` knows such a round already.
  - The background processor hands LDK's events to LDK Node before it persists
    the `ChannelManager` (`lightning-background-processor/src/lib.rs:1034`,
    `:1133-1145`), and a round awaiting signatures is persisted with the
    wallet's contribution (`channel.rs:3189-3222`) and resumed
    (`should_reset_pending_splice_state`, `:7865-7890`). Inference: a crash
    after a failure is recorded can bring its round back. LDK lists it in
    `splice_details` as `AwaitingSignatures` (`to_details`, `:3593-3607`).
  - On the LSP's `tx_signatures`, LDK queues the wallet's, broadcasts, and
    queues `SpliceNegotiated`, with no monitor update to hold them until the
    `ChannelManager` is persisted (`internal_tx_signatures`,
    `channelmanager.rs:13066-13142`). A manager persisted before that holds
    the round without the LSP's signatures. On a force-close from there,
    `holder_tx_signatures` is `None` when the LSP sends first
    (`interactivetxs.rs:571-582`), so LDK raises `SpliceNegotiationFailed`
    with `ChannelClosing` (`channel.rs:7911-7965`;
    `fail_splice_awaiting_signatures_on_channel_close`,
    `splicing_tests.rs:6689-6853`). So after a crash that follows the sending,
    the reported failure is of a round that can confirm. LDK Node's tests
    (added at `8e9ea25`, at `tests/integration_tests_rust.rs:8399, 8424` at
    `a56fe9d`) reproduce it on two nodes
    (`splice_out_reported_failed_after_a_crash_confirms`,
    `splice_out_reported_failed_after_a_crash_dies_once_the_close_settles`):
    the query calls the round `Signed` throughout, and `Dead` once the close
    is 6 blocks deep, with an event.
  - A round awaiting signatures that the wallet has signed, or the LSP has
    committed to, cannot be cancelled (`channel.rs:14196-14205`), and it
    resumes after a reconnect or restart (`:7865-7890`). A cooperative close
    is refused while the channel is quiescent (`:15557-15563`).
  - A splice request that waits for quiescence is not persisted (TLV 65,
    `channel.rs:17617`), while a round awaiting signatures is, with the
    contribution that carries its id (`:3189-3222`).
  - LDK drops an event from its queue only after LDK Node has handled it
    (`channelmanager.rs:3700-3715`), so a failure already in LDK Node's queue
    can still count as pending in LDK. Inference: a crash between the two
    writes leaves the failure in LDK Node's queue, and in LDK the round as it
    was before. On the restart LDK asks LDK Node again to sign such a round
    (`:21561-21582`).
  - A disconnect ends a splice only before it awaits signatures
    (`channel.rs:1843`, `:7865-7890`), and only a round that awaits them is
    written (`:17548-17558`). A round given up, by a `tx_abort`, a cancel or a
    close, takes its signing session with it (`:7976-7982`). A `tx_abort`
    after the peer's `commitment_signed` closes the channel instead
    (`:2121-2138`).
  - LDK's background loop hands events to LDK Node, sends messages to the
    peer, and then writes the `ChannelManager`, in that order
    (`lightning-background-processor/src/lib.rs:1034`, `:1051`,
    `:1133-1145`). So a `tx_abort` can leave a node that then crashes and
    has the round again.
  - On a `channel_reestablish` naming a round in `next_funding`, LDK answers
    `tx_abort` if it has no signing session. If it has one for that txid, it
    sends its `commitment_signed` or `tx_signatures` again. If it has one for
    another txid, it closes the channel while it still waits for that round's
    `tx_signatures`, and else answers `tx_abort`
    (`channel.rs:11259-11326`).
  - LDK reports a splice it refuses only by the error it returns, with no
    `SpliceNegotiationFailed` (`channelmanager.rs:7411-7414`).
  - LDK closes a channel whose funding loses its last confirmation, if the
    funding's minimum depth is above zero (`channel.rs:13097-13113`).
  - `ChannelManager::splice_request_pending` looks for undelivered
    `ChannelReady` and `SpliceNegotiationFailed` events, not
    `SpliceNegotiated` (`channelmanager.rs:5514-5557`), which a force-close
    queues after `ChannelClosed` (`channelmanager.rs:4888-4918`).

- Read on 2026-12-24 in BOLT 2, through bkb, on a round one side gave up:
  - Message Retransmission, on `next_funding`: if the txid "matches the latest
    interactive funding transaction", the receiver "MUST retransmit its
    `commitment_signed`" if asked, and send its `tx_signatures` in turn. If it
    sets another `next_funding` itself, it "MUST send an `error` and fail the
    channel". "otherwise: MUST send `tx_abort` to let the sending node know
    that they can forget this funding transaction."
  - The `tx_abort` Message: the sender "SHOULD forget the current negotiation
    and reset their state", as does a receiver, "if they have not sent
    `tx_signatures`". It is a SHOULD, so a node that still has the round falls under
    the first rule above.
  - On a splice's `commitment_signed`: "Once peers are ready to exchange
    commitment signatures, they must remember the details of the splice
    transaction to allow resuming the signatures exchange if a disconnection
    happens."
  - Inference: an LSP that never heard of the failure, or lost it in a crash
    of its own, follows BOLT 2 when it completes the round.
- Checked on 2026-12-26 in `rust-lightning` `b050555cf`,
  `lightning/src/ln/channel.rs:11685-11707`: `closing_negotiation_ready()`
  requires `pending_splice.is_none()`, `pending_inbound_htlcs.is_empty()`,
  `pending_outbound_htlcs.is_empty()`, `pending_update_fee.is_none()`, and
  `remote_announced_update_fee.is_none()` before cooperative closing
  negotiation begins.

## Open Questions

- **A limit on a sweep's fee rate.** LDK's sweeper takes its estimate from
  LDK Node, and none of the wallet's fee limits covers it. The only cap is
  LDK Node's 2,000 sat/vB (Evidence), and a batch bumped under it can pay
  for outputs worth less than their fee (Failure Modes). Open: the limit's
  default, and whether a sweep above it waits for fees to fall or goes out
  at the limit. Settled with a fee rate limit in rust-lightning's sweeper.
- **Telling LDK's sweeper that a broadcast was refused.** A refused
  replacement stays the sweep's recorded spend, and the one LDK
  rebroadcasts, until a sweep confirms or a later bump replaces it
  (Failure Modes). The wallet does not show that txid, so only LDK Node's
  own report is wrong. Settled by a broadcaster in rust-lightning that
  reports what the backend accepted.
- **Zero-conf splice-out.** The LSP could lock a pure splice-out at zero
  confirmations, saving the wait after every send, if it did so only when
  the splice's fee rate is at least its own estimate. That is an LSP patch
  that decides depth by contribution kind and rate. Settled if the
  one-block wait proves slow in use.
- **On-chain receive at zero confirmations.** A deposit waits one
  confirmation, then the LSP's depth. Phoenix avoids this with
  swap-in-potentiam addresses that the user cannot spend alone before a
  timeout, so the LSP can lock at once. Settled by a spec for those
  addresses, and by LDK splicing a two-party input.
- **The LSP's depth by amount.** At one block, the LSP's exposure is a
  one-block reorg plus a double-spend of the deposit, bounded by the
  deposit. A depth that grows with the amount would bound it further.
  Settled by the LSP's operator.
- **Bumping a stuck splice-in.** A splice-in bids the estimate and cannot be
  bumped from any surface. Whether the wallet bumps it itself, up to the
  limit, when a receive needs inbound or a send is refused. Settled once a
  stuck splice-in is seen in use.
- **A send merged into the wallet's pending splice.** An RBF may carry a new
  contribution (BOLT 2), so a send could join an unlocked splice-in instead
  of being refused. Settled with the bumping question.
- **One splice for a send and the coins waiting.** A send could also spend
  coins held over the limit in the same splice. Settled by whether held
  coins prove common.
- **The mempool's own floor.** A rate of 1 sat/vB may sit under the chain
  source's current mempool minimum and never relay. LDK Node reads that
  minimum only from bitcoind (`get_mempool_minimum_fee_rate`,
  `src/chain/bitcoind.rs:1024`), and Blockstream's electrs does not serve a
  route for it, only `/fee-estimates` (`src/rest.rs:1764` at `a5e1bd6ed`, read
  2026-12-14). Settled by an endpoint for it upstream.
- **RBF on a zero-conf channel, upstream.** The per-splice rule reads BOLT 2's
  "`option_zeroconf` has been negotiated" as the channel type (Evidence), and
  bumping relies on that reading until the BOLTs answer, because waiting would
  leave a stuck splice-in unbumpable. On the other reading, a peer may answer
  the wallet's `tx_init_rbf` by failing the channel, where upstream LDK
  answers with `tx_abort` (Evidence). Both ends run the patch (Boundaries), so
  the wallet has no such peer. Settled by asking on the BOLTs whether a splice
  with a nonzero depth may be RBFed on such a channel. If not, the patch is
  withdrawn and the fallback in "Zero confirmations and fee bumping" applies.
- **A wallet-opened channel.** Opening from the wallet would splice nothing
  and spend the deposit at once. It needs the LSP to treat such a channel as
  an LSPS2 client channel, with zero reserve and no anchor reserve. Settled
  if waiting for the first Lightning receive proves a wart.
