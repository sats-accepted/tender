# Spec 03: Balance, on-chain receive and send

## Motivation

Spec 00 promises one balance: on-chain funds the wallet receives are spliced
into its one channel with the LSP, and on-chain sends are spliced out of it.
This spec describes that mechanism. It covers when the wallet splices, at what
fee rate, what the user sees while a splice confirms, and what happens when
one fails.

A splice is not an ordinary on-chain transaction. The channel has room for one
splice the wallet takes part in at a time, and the LSP does not serve any
LSPS2 buy while one is unlocked (External evidence). A slow splice therefore
holds up receives that need new inbound capacity and every further splice.
That is why the fee rate, fee bumping and confirmation depths below matter
more here than in an ordinary on-chain wallet.

**Rejected: an on-chain balance beside the Lightning one.** That is two
balances, which spec 00 rules out. On-chain coins are shown as pending,
never as a second number the user can spend.

**Rejected: a splice-in the user starts.** The user would be managing the
channel. The wallet splices in every confirmed coin itself, and no surface
has a command for it.

**Rejected: checking for new coins on a timer.** That is a poll for
something `tender-ldk-engine` knows the moment its on-chain sync applies.
`crates/ldk-engine` raises an event instead (External evidence), and the
patch is offered upstream to LDK Node.

**Rejected: splicing in unconfirmed coins.** LDK Node funds splices from
confirmed coins only (External evidence). If the sender replaces an
unconfirmed parent, a splice that spends it becomes invalid after it is
signed. That leaves the channel's splice slot holding a funding that can never
confirm (inference). The most it would save is one block.

**Rejected: opening a channel from the wallet when it has none.** The LSP
treats a channel the wallet opens as a routing channel, not an LSPS2 client
channel:
- the LSP keys its splice depths by an LSPS2 buy, so the wallet's channel
  would get LDK's defaults, and every later buy on it would fail;
- it holds a reserve against the wallet;
- it keeps an anchor reserve of its own for the channel.

(External evidence.) Instead, the wallet holds its coins until its first
Lightning receive opens the channel, then splices them in.

**Rejected: close, then sweep, to send the whole balance.** rust-lightning
implements only the legacy cooperative close, in which the funder, the LSP,
pays the closing fee (External evidence). The LSP would pick its rate, and no
limit of the wallet's would apply. The LSP's side of the channel would also go
back on chain, so the next receive would need a new channel, a new opening fee
and another zero-conf open. Splicing out the maximum costs one transaction at
the user's fee rate and keeps the channel's inbound capacity for the next
receive. Closing the channel to leave the LSP is a separate act
(Closing the channel).

**Rejected: splicing out at zero confirmations.** The LSP would lock the
splice before it confirms, at a fee rate the wallet chose. The splice is a
version-2 transaction and the commitment is TRUC, so the LSP could not get a
commitment confirmed until the splice did. It also does not own an output of a
pure splice-out that it could bump (External evidence). Its in-flight HTLCs
would then depend on a fee rate the client picked. With the LSP's depth at one
block, the wait this would save is one confirmation (Open questions).

**Rejected: a contribution joining the peer's splice.** LDK merges a queued
contribution into the peer's splice when it is the acceptor. It aborts the
peer's splice when that splice's fee rate is over the queued contribution's
maximum (External evidence). Either way, one side's splice is held to the
other side's depth or fee rate. An LSPS2 buy that should lock at zero
confirmations would wait for the LSP's depth, or a deposit would cancel a buy.
The fix belongs in rust-lightning, where a contribution must go only into a
splice its owner initiates.

## Behaviour

Wire request, response, balance, activity and event schemas live in
`crates/api` (`Address`, `NewOnchainPayment`, `OnchainPayment`,
`OnchainPaymentState`, `BumpOnchainPayment`, `Balance`, `PendingPart`,
`ActivityEntry`, `ActivityKind`, `ActivityPage`, `ActivityCheckpoint`,
`Changed`, `HeldPart`). This section defines the observable rules, invariants,
state transitions and error semantics.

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
- The wallet splices in its confirmed coins that it has not reserved, all of
  them in one splice, with no change output, when all of these hold:
  - its channel with the LSP is usable;
  - no splice the wallet contributes to is being negotiated or waiting to
    lock;
  - no closed channel has an open claim that needs its coins (below);
  - no bought invoice holds the coins back (Receives and the splice slot);
  - the fee rate resolved for it (Fee rate, below) is within the limit;
  - the splice's fee is at most the splice-in fee share of the coins;
  - what the splice adds to the channel is at least LDK Node's 546 sat dust
    limit (External evidence).

  A coin worth at most its own input fee at that rate is left out, and decided
  on again as the rate changes. What the splice adds to the channel is the
  coins less the fee. Before LDK locks the coins or commits the contribution,
  it verifies the built contribution against the wallet's expected coin total,
  maximum fee and fee rate. On a mismatch it locks nothing and refuses, and
  the wallet removes its pre-LDK record, raises `splice_in_failed` with
  `contribution_mismatch` once, keeps the event loop running, and waits for
  the next trigger rather than retrying in a loop (Failure modes).
- A closed channel's claim is open until a confirmed transaction spends the
  output it claims. The one exception is an anchor claim, which fee-bumps the
  wallet's own close. It clears once a commitment that spends the channel's
  funding output confirms. An anchor claim always needs coins. HTLC claims
  need them only when they are worth enough to pay the minimum relay fee rate
  (External evidence). While any such claim is open, confirmed coins stay on
  chain for it and show as `waiting`, even with a usable channel. With no
  usable channel they show as `no_channel`.
- The splice-in fee share defaults to 30%, the relative limit lightning-kmp,
  the library behind Phoenix, applies to its own splice-ins (External
  evidence). The daemon's `--max-splice-in-fee-percent` overrides it with a
  whole percent. It floats with the fee rate. A single-coin splice-in is about
  218 vB (External evidence), so at 2 sat/vB coins worth about 1,500 sat go
  in. Every splice-in holds the channel's splice slot until it locks, refusing
  receives that need new inbound meanwhile, so without the share anyone who
  knows an address could keep them refused for the price of a dust coin a
  block. With it, each such splice costs them more than three times its fee,
  paid to the wallet.
- The wallet decides this again, as a pure function of the channel's state,
  its coins, the estimate and the limit, at each of these:
  - at start;
  - on each on-chain sync that changes the wallet's transactions or its chain
    tip;
  - when the channel becomes usable;
  - when a splice the wallet contributed to locks or fails;
  - when a payment is received, once its invoice is recorded as paid.

  Re-deciding on each block covers coins held over the limit as fee estimates
  fall.
- A deposit that arrives while the wallet has no channel waits. The first
  Lightning receive opens the channel (spec 00, Liquidity), and the deposit is
  spliced in once that channel is usable.
- The coins are spendable in the channel once both ends have sent
  `splice_locked`. The wallet locks a splice it contributes to after one
  confirmation. The LSP locks one at its own configured depth. The wallet
  cannot learn that depth, because `splice_init` and `splice_ack` do not carry
  a depth (External evidence).

### Sends on chain

- `POST /onchain-payments` (`NewOnchainPayment` in `crates/api`) sends to a
  Bitcoin address of the wallet's network, for an amount or `all` and an
  optional priority or fee rate. Its `id` is chosen by the client, so a retried
  request pays once.
- With a usable channel, a send is a splice-out from the channel. The amount
  goes to the address, and the fee comes out of the channel balance on top.
  `all` splices out the most the channel allows at that fee rate. With no
  reserve held against the wallet, that is the whole balance less the fee,
  bounded by LDK's minimum channel value and by keeping a commitment output
  (External evidence). The channel stays open.
- With no channel and no unresolved closed channel, a send spends the wallet's
  confirmed, unlocked on-chain coins directly (at least one confirmation), and
  `all` spends every confirmed, unlocked coin (leaving locked and unconfirmed
  coins out).
- With a channel, a send never spends on-chain coins. Coins not yet spliced in
  stay pending and splice in as above. One narrow exception applies to an
  already-signed unconfirmed direct send: if a channel opens before it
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
  - a named rate is below 0.1 sat/vB (100 sat/kvB) (`400`), or below the medium
    estimate without `below_estimate` (`422`, with the estimate);
  - the address is not of the wallet's network, or the amount is not a whole
    number of satoshis (`422`);
  - the channel is offline, opening or closing, or with no channel listed a
    closed channel is unresolved (`lightning_balances` non-empty), or the node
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
- A send can be previewed (`Wallet::preflight_onchain`). The preview says what
  would arrive, the on-chain fee on top of it, the rate and the estimate, and
  whether the channel or the on-chain coins would pay, with what the coins leave
  out. It takes no `id`, and it is refused for whatever a send would be refused
  for that can be known without sending: everything above but what depends on
  the `id` or the splice slot, a duplicate included unless allowed.
  - It only reads. It writes nothing, adds nothing to the feed, and takes
    neither the splice slot nor a send's lock, so it never waits for them. It
    judges an earlier send as a send would, without recording that judgement. An
    earlier send whose record is in use is taken as that record reads.
  - For a splice-out and for `all` of the on-chain coins, the amount and its fee
    are read together. For an exact amount from on-chain coins the fee is an
    estimate, as coin selection can be random (External evidence).
  - It reserves nothing. The send decides again from the balance, the coins and
    the estimate it finds, and can pay a different fee, move a different `all`
    or be refused. With no rate named it stays within the limit.
  - All three priorities can be previewed at once
    (`Wallet::preflight_onchain_tiers`), from one read of the funds and the
    estimates. Each gives its rate, whether that rate is over the limit, and
    what would arrive and the fee, or why that rate cannot pay. A rate over the
    limit is still priced, so a surface can show what it would cost. The
    preview also says whether the three rates are equal, and whether none is
    above 0.1 sat/vB.
- A send is in one of five states (`OnchainPaymentState` in `crates/api`):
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
  confirms, and its `txid` becomes that one's. A reorg can take a `confirmed`
  or `conflicted` send back to `confirming`.
- A `POST` whose `id` is a failed send with the same request tries it again,
  but only if, for every `user_splice_id` on the send's record, LDK has no
  splice pending and LDK Node has no round that may still confirm. Otherwise
  it is `409`. A failure LDK reports is not proof that nothing was signed
  (Records and restarts). One whose `id` is a send in any other state
  (`conflicted` included, so a reorg cannot turn a retry into a second
  payment), or a send with a different request, is `409`, with the send's path
  in `Location`.
- `POST /onchain-payments/{id}/bump` (`BumpOnchainPayment` in `crates/api`)
  replaces a `confirming` send's transaction at the fee rate it gives and
  returns `200 OK` with the `OnchainPayment`:
  - a splice-out by channel-only RBF of the splice (never spending on-chain
    coins). The response returns the payment refreshed against prior splice
    rounds (excluding the new bump) while the replacement negotiates. The
    replacement transaction or failure arrives on `/events`
    (`onchain_payment_confirming` with the new `txid`, or
    `onchain_payment_bump_failed`);
  - a direct send by RBF of the transaction, keeping an output of exactly the
    send's amount to its address, persisting the prepared replacement before
    best-effort broadcast and returning the updated payment (or the refreshed
    state if broadcast was skipped because the send already resolved).

  The rate must be one the replacement can carry: above the transaction's own
  rate and enough for the replacement rules (External evidence). A splice-out's
  replacement needs at least 27 sat/kWu (about 0.11 sat/vB) more than the last
  round, or 25/24 of it plus 2 sat/kWu if that is higher. A direct send's needs at least
  250 sat/kWu (1 sat/vB) more, which is BDK's fixed increment (External
  evidence). Anything less
  is `422` (`/problems/bump-fee-rate-too-low`, with `fee_rate_sat_per_kvb` and
  `min_fee_rate_sat_per_kvb`). Insufficient channel or on-chain funds is `422`
  (`/problems/bump-insufficient-funds`, with `fee_rate_sat_per_kvb`). A bump
  names its rate, so no limit applies to it. An `id` with no send (or invalid
  hex) is `404`. A rate under 0.1 sat/vB is `400`
  (`/problems/fee-rate-too-low`). A send not `confirming` is `409` (`/problems/onchain-payment-not-confirming`). One
  that cannot be bumped is `409` (`/problems/onchain-payment-not-bumpable`). A
  channel with an active splice or bump is `409`
  (`/problems/onchain-payment-bump-in-progress`). A direct bump while a closed
  channel has unresolved funds is `503` (`/problems/channel-unusable`). A node
  refusal is `503` (`/problems/bump-refused`).

### Fee rate

- Two numbers set an on-chain fee: the rate the wallet bids, and the limit on
  that bid when the wallet chooses it.
- A splice-in bids LDK's funding-fee estimate, which targets confirmation
  within 12 blocks (External evidence).
- A send bids the estimate of one of three priorities, or names its own rate:

  | Priority | Confirmation target |
  |---|---|
  | low | 144 blocks, about a day |
  | medium, the default | 6 blocks, about an hour |
  | high | 1 block, about 10 minutes |

  The estimates are unadjusted, never cross (low is at most medium, medium at
  most high), and can go as low as 0.1 sat/vB.
- A rate the send names is used as given, with no limit check, as long as it
  is at least 0.1 sat/vB, the default minimum relay fee rate of Bitcoin Core
  (External evidence). It has a resolution of 0.001 sat/vB (1 sat/kvB), and is
  bid rounded up to whole sat/kWu. LDK carries a splice's rate in 32 bits of
  sat/kWu (External evidence), so from about 17,179,870 sat/vB the most a send
  can pay is zero. One below the medium estimate is `422`, naming the
  estimate, unless the request also sets `below_estimate`. Such a send can hold
  the channel's splice slot, and with it receives that need new inbound, until
  it confirms.
- A rate the wallet chooses is checked against the limit:
  - a send over the limit is refused, naming the estimate and the limit;
  - a splice-in over the limit is held and reported, naming both, and decided
    again on the next trigger.
- A splice and a send each have a limit on the rate the wallet chooses (spec
  00, Fee limits):
  - a splice-in's defaults to 25 sat/vB, and the daemon's
    `--max-splice-in-fee-rate-sat-per-vb` overrides it;
  - a send's, when it names no rate, applies to every priority, defaults to
    15 sat/vB, and the daemon's
    `--max-onchain-send-fee-rate-sat-per-vb` overrides it.

  They are split because the two differ in who is waiting. A splice-in runs
  without anyone asking for it, so a tight limit would leave deposits unspliced
  through ordinary rises in fees. A send has a user present who can name a rate
  in one step, so its limit is lower and catches a moderate spike before the
  wallet pays for it unasked. In the year to 2026-12-04 the blocks' median fee
  rate, averaged over each eight-hour window, never passed 7 sat/vB, so 15
  sat/vB lets ordinary traffic through. Over three years, averaged over
  twelve-hour windows, it was above 25 sat/vB in about one window in nine. All
  of those windows were fee spikes (External evidence). A splice-in held by
  its limit only waits, and at 25 sat/vB a single-coin splice-in costs about
  5,500 sat. That limit is also the splice-in's absolute bound, in place of
  lightning-kmp's 2,000 sat cap.
- The wallet's force-close and its claims have a third limit,
  `MaxCloseFeeRate`, 25 sat/vB by default, with `allow_close_fee_above_limit`,
  on by default. A fee over it is not refused or held. Spec 00, Fee limits,
  says what the wallet pays instead.
- A closed channel's sweep has a fourth pair of limits, matching a splice-in's
  defaults: `MaxSweepFeeRate`, 25 sat/vB by default
  (`--max-sweep-fee-rate-sat-per-vb`, `TENDER_MAX_SWEEP_FEE_RATE_SAT_PER_VB`),
  and `MaxSweepFeeShare`, 30% by default, 1..=99
  (`--max-sweep-fee-percent`, `TENDER_MAX_SWEEP_FEE_PERCENT`). Both are static
  startup configuration; raising either takes a restart. LDK's sweeper defers a
  fresh sweep (and any orphaned output left behind by a partial confirmation)
  when the `OutputSpendingFee` estimate exceeds `MaxSweepFeeRate`, when the
  estimated sweep fee exceeds `MaxSweepFeeShare`% of the swept value, or when
  the sweep cannot pay its fee plus a non-dust output. Already-broadcast
  unconfirmed sweeps (`PendingFirstConfirmation`) bump up to `MaxSweepFeeRate`
  and rebroadcast unchanged once capped, and are never blocked by
  `MaxSweepFeeShare`.
- The daemon refuses to start when the removed
  `--max-onchain-fee-rate-sat-per-vb` or
  `TENDER_MAX_ONCHAIN_FEE_RATE_SAT_PER_VB` is set, naming both replacements.
  Ignoring it would raise a tighter limit to the defaults without a word.
- The library takes and reports a send's rate in sat/kvB. The limits and
  `/balance` are in whole sat/vB. The core bids in sat/kWu
  (1 sat/vB = 250 sat/kWu) and has two floors:
  - a send, direct or spliced out, is at least 25 sat/kWu (0.1 sat/vB);
  - a splice-in, its limit, the close limit and the sweep limit are at least
    LDK's 253 sat/kWu (External evidence), so a limit of 1 sat/vB is 253
    sat/kWu and never holds an estimate at LDK's floor.

  A named rate and a limit show exactly as given. An estimate shows exactly in
  sat/kvB (253 sat/kWu is 1.012 sat/vB). One shown in whole sat/vB rounds up,
  so it is never below what would be paid; for a held sweep's
  `fee_over_limit`, the limit floors `max_feerate_sat_per_1000_weight / 250`
  (with a floor of 1 sat/vB) while the estimate rounds up, preserving
  `estimate > limit`.
- The maximum rate LDK may accept in negotiation is the bid itself. The
  wallet's contribution does not join any other splice, so nothing should
  raise the rate.
- A send bid below the medium estimate keeps the channel's splice slot busy
  until it confirms and locks. The send's resource carries the rate and the
  estimate it was made against (its priority's, or for a named rate the medium
  one), so a surface can say so before the user waits.

### Zero confirmations and fee bumping

- The wallet's splice depths:
  - inbound 0: the LSP's own splices, buys included, lock at once, as spec 00
    asks;
  - outbound 1: a splice the wallet contributes to locks at one confirmation.
- The LSP's depths:
  - outbound 0;
  - inbound 1. An operator may set more, at the wallet's cost. Until the
    wallet's splice locks, receives that need new inbound and sends on chain
    are refused, so each further block lengthens that refusal after every
    deposit and every send. LDK's default of 6 (spec 00, External evidence)
    makes it about an hour each time.
- A splice can be fee-bumped by RBF until a `splice_locked` has been sent for
  it, if its own effective depth is above zero at both ends. A splice the
  wallet contributes to therefore can be bumped. An LSPS2 buy splice, locked
  at zero, cannot.
- Bumping rests on rust-lightning taking per-splice RBF (Boundaries &
  constraints; Open questions, "RBF on a zero-conf channel, upstream"). If it
  cannot, no splice on the channel can be bumped. The wallet then has no
  `bump`, and every splice bids at least the estimate. A named rate may only
  raise the bid, and `below_estimate` is refused.
- Neither side's queued contribution joins the other's splice, or aborts it.
  It is initiated by its owner once the channel is free.
- If both sides send `stfu` at once, BOLT 2 makes the funder, the LSP, the
  initiator (External evidence). The LSP's splice goes first, and the wallet's
  contribution waits for it.

### Receives and the splice slot

A receive that needs new inbound capacity and a splice of the wallet's want
the same slot. The LSP sells the receive's invoice either way, but while the
wallet's splice is unlocked it can only hold the payment, usually until the
payment is too close to expiry to deliver (External evidence). So whichever
began first goes first, and a bought invoice counts as begun until it is paid
or expires.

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
  decides again, reading the channel and the bought invoices, once it excludes
  buys. A splice-in's start that finds a buy or a send's start under way takes
  its turn when those in flight end, and the event loop never waits for them.
  A receive waits up to 10 s for a start, or for the buys one is queued
  behind, and is then refused with `503`. One whose caller goes away while it
  waits buys nothing. Once the buy has begun it goes on without its caller, so
  that no invoice goes unrecorded, and a stop waits for it, within a bound
  (spec 01, Processes).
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
  new funding (spec 00, External evidence).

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
  on-chain wallet, and no one call reads all three. The wallet prefers missing
  funds for one read to counting them twice:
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
  - It counts only what nothing else can hold too (`closing`, below), and sets
    `uncounted` for the rest.
- One Lightning payment carries no more than the channel's in-flight cap: the
  LSP's advertised cap, which at 100% is `u64::MAX`, capped at each funding's
  value, so it rises with a splice-in and falls with a splice-out (spec 00,
  Boundaries & constraints). The cap bounds the HTLC the wallet offers the
  LSP. That HTLC carries the amount and every routing fee on the route, and
  LDK's router takes the limit LDK reports for the next HTLC as the first
  hop's liquidity, so it never routes over the cap (External evidence). That
  limit is the lower of what the HTLCs already in flight leave of the cap and
  of the wallet's balance, so other sends pending lower it.
  - A Lightning send whose amount alone is over that limit is refused before
    it is tried (`422`, `/problems/amount-over-limit`, with `limit_msat`). No
    route can carry it, in one part or several, since every part leaves over a
    usable channel (External evidence). The limit is the sum of those
    channels' limits, as LDK can split a payment over them. It is read once,
    after the send's waits. One that rises after the read costs a refusal that
    records nothing, and one that falls leaves the node to refuse the send.
    Before the refusal the store is read again, as the send that lowered the
    limit may be this one's twin, and a repeated send is answered with the
    first (`409`, spec 01).
  - One whose amount is within it, but whose amount plus routing-fee limit is
    not, is sent. If the node finds no route for it as it begins (`422`
    `/problems/send-refused`, spec 01), the refusal names that limit, read
    again after it, in `limit_msat` beside `max_routing_fee_msat`, since
    either may be why. LDK says that no route fit but does not say which limit
    caused that (spec 00, External evidence). With no snapshot of the network
    the refusal is `503` instead (spec 00, Routing), as a retry may get one. A
    later attempt's failure carries LDK's reason only.
- `pending_msat` is the sum of `pending` (`Balance` and `PendingPart` in
  `crates/api`). A part is funds that are neither spendable nor resolved, and
  no guarantee that they arrive:
  - `below_dust`: confirmed coins whose splice-in would add less than LDK
    Node's dust limit after fees;
  - `below_fee`: confirmed coins each worth at most its own input fee at the
    resolved rate;
  - `closing`: a closed channel's funds, one part per channel, before the fee
    of the sweep that brings them to the on-chain wallet, with `unlock_height`
    set to the block at which LDK releases the last of them and null once it
    has. It holds outputs LDK has released to its sweeper and the sweeper has
    not yet spent, and the wallet's own output of its own confirmed commitment
    while the `to_self_delay` runs. Only the second has an `unlock_height`, so
    it takes a close of the wallet's own (Failure modes). When `unlock_height`
    is null and LDK's sweeper is holding the channel's released output under
    its fee policy, optional `held` names why (`fee_over_limit`,
    `fee_over_share`, or `uneconomic`; omitted when not held, and never set
    while `unlock_height` is non-null). When several released outputs of one
    channel carry holds, the channel reports the highest-precedence hold
    (`fee_over_limit`, then `fee_over_share`, then `uneconomic`, then none),
    and for `fee_over_share` or `uneconomic` its fee is the largest standalone
    fee of any single held output on that channel;
  - `fee_over_limit`: confirmed coins held because the estimate is over the
    limit;
  - `fee_over_share`: confirmed coins whose splice fee is over the splice-in
    fee share;
  - `incoming_payment`: an HTLC to the wallet not yet claimed;
  - `no_channel`: confirmed coins waiting for a usable channel;
  - `outgoing`: a stuck send (below), what its payments in flight on an open
    channel hold, routing fees included, with `timeout_height` as the last
    block at which one of them expires. The send can time out only after that
    block, and may still succeed. A payment too small for an output of its own
    on the commitment has the height too, though nothing on chain could time
    it out;
  - `splicing`: what a splice-in adds, from its negotiation until it locks;
  - `unconfirmed`: an unconfirmed output of the on-chain wallet;
  - `waiting`: confirmed coins waiting for the next splice-in to start, while
    another splice of the wallet's is unlocked, while a closed channel has an
    open claim that needs them, or while a bought invoice holds them back.

  A send in flight is in neither number. It has left `spendable_msat`, and
  within seconds it is the payee's or is back. One still in flight after the
  stuck-send threshold is shown as `outgoing`, wherever it waits, whether with
  a node on the route or in the wallet's own channel for the LSP to answer.
  The threshold is 60 s unless `--stuck-send-after-secs` says otherwise. LDK
  starts no new attempt after 10 s (External evidence), so a send that old has
  nothing left to wait for but an answer. It is a display choice and changes
  nothing about the send. The wallet keeps the time it handed a send to LDK
  Node in memory only, so a send still in flight after a restart is `outgoing`
  at once, and time the host spends suspended may not count towards the
  threshold. A send LDK Node records as succeeded is the payee's in full, even
  while part of it is still in flight.

  A deposit's confirmed coins can appear in two parts when some are worth at
  most their input fee (`below_fee`) and the rest are held or waiting.
- `uncounted` is true when some of the wallet's funds may be in neither
  number:
  - a channel that is listed as closing, in any state: LDK can hold the
    wallet's signature of a close, forget it on a disconnect, and list the
    channel on while the LSP broadcasts that close (External evidence);
  - anything else LDK reports for a closed channel: a close or the LSP's
    commitment not yet six blocks deep, a payment that was on the channel, an
    output of the wallet's that the monitor lists at or past its
    `unlock_height` or while the sweeper lists anything of the same channel, a
    sweep whose transaction is built, until the on-chain wallet has that
    transaction confirmed, and one not built whose channel is unknown. The
    on-chain wallet may already list the same coins. A transaction of the
    LSP's that spends the output instead pays the wallet nothing, so the
    on-chain wallet never has it, and the flag stays until LDK stops tracking
    the output (Failure modes);
  - a channel that changed across every read;
  - a send in flight on an open channel whose record says it failed, is
    missing or cannot be read, or that LDK reports in a state it does not
    name;
  - a splice-in whose record is missing or cannot be decoded, or any
    undecodable splice-in record (Failure modes);
  - locked on-chain coins with no live splice-in candidate and no `negotiating`
    record (for example, coins locked before `funding_contributed` whose
    record is absent, or coins awaiting `DiscardFunding` release), or locked
    unconfirmed coins;
  - a coin still unspent that LDK Node holds locked for a reason it lost,
    whatever splice-in is live. It is never counted as part of a splice-in
    (Failure modes).

  One interval of a closed channel's funds is in neither number with
  `uncounted` false: from LDK's monitor releasing an output until its sweeper
  tracks it, or, for an output that pays the on-chain wallet directly, until
  that wallet's next sync (Failure modes).

### A send of everything

A Lightning send of everything pays an amountless BOLT11, or the invoice an
LNURL-pay service gives for the amount asked (spec 01, Invoices and sends). The
wallet sizes it against the most one payment can carry now, routing fees
included (The balance). Sizing sends nothing: the send that follows names the
plan's amount and routing-fee limit, and is checked as any other.

- The routing-fee limit is the request's, else the configured one, else 1% of
  the amount plus 50 sat (spec 00, Fee limits). The amount is the most whole
  satoshis that, with that limit, fit within what one payment can carry. The
  whole limit is held back without estimating the route's fee, so what a
  cheaper route leaves stays in the balance.
- A service's maximum cuts the amount to the most whole satoshis not over it, and
  the plan says it was cut. A range holding no whole satoshi is refused, as is
  an amount under the service's minimum, which is refused naming the least
  amount one payment would have to carry to send it.
- With no usable channel the send is refused as that, never as an empty
  balance. The wallet does not wait for the channel.
- For an LNURL-pay target, the wallet sizes the send without the service's
  range before it makes any request, and makes none if that leaves nothing. It
  sizes it again, with the range, against the balance read after the service
  answered.
- For an amountless invoice, an earlier send to any invoice the text names is
  answered before the balance is read, as that send may be what emptied it.
- Nothing is reserved. Two sends of everything prepared before either is sent
  are sized against the same balance, and the second can fail for it. A caller
  that sweeps repeatedly prepares the next only once the last one's send is
  over.

### The activity feed

The wallet records a durable, append-and-update activity ledger in
`tender / activity` and `tender / activity_meta` (spec 04; wire DTOs
`ActivityEntry`, `ActivityKind`, `ActivityPage`, `ActivityCheckpoint` in
`crates/api`) that reconciles against the settled balance:

```text
opening_balance + checkpoint_balance + sum(settled_entries) == settled_balance
```

where `settled_balance = spendable_msat + pending_msat`.

There are eight activity kinds, keyed by fixed-width lowercase hex identifiers:

| Prefix | Kind | Source | Net delta (`msat`) |
|---|---|---|---|
| `lr_` | Lightning receive (the claim's `claim_id`, or the `PaymentId` of an event without one) | `PaymentReceived` (Phase 1 writes `lr_` with `finalised: false` before `payment_store` commits `emitted_claim_ids`; Phase 2 flips `finalised: true` after `EventCommit::release()`) | `+amount` |
| `ls_` | Lightning send (`PaymentId`, which for BOLT 11 is the payment hash; the entry holds the hash once it is known) | `Wallet::send`, `PaymentSuccessful`, and `PaymentFailed` (each serialised around reading `Node::payment_record` and updating `ls_`; status, amount, and failure reason follow the record, never downgrading `Settled`) | `-(amount + fee)` when `Settled` with known fee. `0` when `Pending` or `Failed`. `Unknown` while `Settled` without fee until finalised, then `0` |
| `od_` | On-chain deposit (`PaymentId`) | `OnchainWalletSynced` (`tx_type: None`, inbound; Phase 1 writes `od_` with `finalised: false` before BDK persists the sync changeset, and Phase 2 flips `finalised: true` after `EventCommit::release()`). The authoritative `txid` always comes from `Node::onchain_tx_record(payment_id)`, never from `OnchainSyncedTx.txid` (a replaced transaction can emit an older txid under the same `PaymentId`) | `+amount` when `Confirmed` or `Unconfirmed` and still in `list_unspent()`. `0` when evicted or `Conflicted` |
| `os_` | On-chain send (`OnchainSendId`) | `onchain_sends` creation, signing, RBF bump, and settlement | `-(amount + fee) + returned_to_wallet` when `Confirmed`, or `Confirming` while `is_canonical`. `0` when evicted (`!is_canonical`), `Negotiating`, `Failed`, or `Conflicted`. `Unknown` while `Confirmed` without amount/fee until finalised, then `0` |
| `si_` | Splice-in (`UserSpliceId`) | `SpliceNegotiated`, `SpliceDiscarded`, `SpliceNegotiationFailed`, `ChannelReady`, and `OnchainWalletSynced` (committed atomically with `tender / splice_ins` removal in one batch) | `-fee` when `Unconfirmed` or `Confirmed`. `0` when `Conflicted` or `Failed` |
| `ab_` | Anchor bump (`Txid`) | `OnchainWalletSynced` (`TransactionType::AnchorBump`; Phase 1 writes `ab_` with `finalised: false` before BDK persists the sync changeset, and Phase 2 flips `finalised: true` after `EventCommit::release()`) | `-fee` when `Confirmed`, or `Unconfirmed` and `is_canonical`. `0` when evicted or `Conflicted`. The fee is `None` if `sent_sats < received_sats` |
| `cc_` | Channel close (`ChannelId`) | `ChannelClosed` plus confirmed `CooperativeClose`, `UnilateralClose`, `Claim`, and `Sweep` transactions tracked in `tender / activity_meta / close_txs_<channel_id_hex>` (Phase 1 writes `cc_` with `finalised: false` before `ChannelManager` and BDK commit, and Phase 2 flips `finalised: true` once committed) | `0` while `Closing`. Once `Settled`, `claimed - channel_balance` for cooperative closes that carry `channel_balance`, `-fee` when `channel_balance` is absent and fee is known, `Unknown` when both are absent until finalised, then `0` |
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
  starts (External evidence). Cooperative closes record `fee = 0` for
  LSP-funded channels and expose `close_loss = channel_balance - claimed - fee`.
  Every force close (`LocalForce`, `RemoteForce`, `Revoked`, `Other`) leaves
  `channel_balance` absent so settled reconciliation books the exact net loss
  without a spurious `close_loss` offset.
- **Multi-channel batch sweeps and late sweeps.** When a confirmed `Sweep`
  transaction spends outputs from multiple channels, input amounts from
  `PendingSweepBalance` split `fee_sats` pro rata using largest-remainder
  rounding. The split is attached only if the entries used cover every channel
  of the sweep and their amounts less `fee_sats` equal what the wallet
  received. Those are the entries naming the sweep or, where they do not add
  up, every entry of its channels, which takes in one naming another spend,
  such as a lost fee bump. Otherwise, or with `fee_sats` unknown, nothing is
  attached, and settled reconciliation books the payout. A replay does not
  overwrite an attached transaction, and only fills in a fee it was missing.
  Only confirmed `CooperativeClose`, `UnilateralClose`, `Claim`, and `Sweep`
  transactions attach to `cc_<channel_id>`. A close with
  `last_local_balance_msat == Some(0)` (or both `channel_funding_txo` and
  `last_local_balance_msat` absent) and no attached or pending balances is
  skipped. If a late confirmed sweep or claim attaches after finalisation, the
  entry updates under the writer lock and adjusts the in-memory settled sum by
  the difference. If a late confirmed sweep or claim arrives for a channel
  whose `cc_` row was already folded into the checkpoint (`existing` absent
  and `checkpoint_count > 0`), no new `cc_` row is rebuilt on top of the
  checkpoint, and settled reconciliation absorbs the late sweep.
- **Finalisation and read-only live joins.** Entries finalise once confirmed
  at least `6` blocks deep (`FINALIZATION_DEPTH = 6`, matching
  `ANTI_REORG_DELAY`), immediately on creation or settlement (`lr_` after
  Phase 2 commit release, `ls_::Settled`, and `un_`), or immediately for
  terminal zero-delta entries (failed `si_`, and non-open failed or conflicted
  `os_`). In Phase 1, newly settled `lr_`, `od_`, `ab_`, and `cc_` rows stay
  `finalised: false` until their engine producer commits (`payment_store`
  `emitted_claim_ids`, BDK `persist_staged()`, or `ChannelManager`
  persistence); Phase 2 flips `finalised: true` after `EventCommit::release()`
  (and startup post-scan finalisation completes any crash-left committed rows
  using `is_claim_committed_async`, `committed_tx_statuses`, and
  `is_channel_close_committed`). An `os_` entry does
  not finalise at any depth while its send stays in the open set, including
  when a request or baseline seeding writes it; it finalises once the send
  leaves the set. Failed `ls_` sends
  have zero delta and are foldable into the checkpoint, while remaining
  unfinalised so a retry can reuse the key. A `cc_` entry transitions to
  `Settled` under the same predicate that clears `uncounted` for that channel
  (no live channel entry, no `lightning_balances`, and every
  `PendingSweepBalance` confirmed), and finalises only when either:
  - at least one attached payout transaction is present and every attached
    transaction is `>= 6` blocks deep,
  - its recorded closing transaction is `>= 6` blocks deep,
  - it is a cooperative close with `channel_balance == Some(0)` (a dust-only
    close never finalises before its closing transaction reaches depth 6 or
    the no-payout wait below completes), or
  - it has no attached payout transactions and no BDK-tracked closing
    transaction, and `best_block_height - settled_at_height >= 6`, where
    `settled_at_height` is recorded in `close_txs_<channel_id>` when the close
    is first observed `Settled` with zero attached transactions (unblocking
    sub-dust force closes and dust-only cooperative closes that BDK drops).

  `Wallet::activity` serves directly from `tender / activity` without waiting
  for the background index scan and applies read-only live status joins only
  to unfinalised entries, never mutating KV on read.
- **A splice-in's record owns its `si_` entry.** While `tender / splice_ins`
  holds a readable record of a splice-in, the on-chain sync leaves its entry
  alone, and reconciling the record writes it. A fee bump adds a signed
  candidate and replaces none, and any candidate can be the one that confirms.
  - The entry reports the confirmed candidate, else the last signed, with the
    amount and fee LDK reported for that `txid`, else those of the first round.
  - A candidate that locks removes the record. The entry finalises once that
    candidate is 6 blocks deep.
  - A confirmed candidate 6 blocks deep finalises the entry even if nothing
    locks, as when the channel closed first. The record stays.
  - Only a signed round, a failure, and the activity baseline create the entry.
    A later confirmation, lock, or partial discard only updates an existing
    entry, so none recreates an entry since folded into the checkpoint.
  - A conflicted candidate does not finalise the entry while the record holds
    another. The splice-in fails as `conflicted` once every candidate is
    conflicted 6 blocks deep.
  - A discarded candidate leaves the record. The splice-in fails once none is
    left. A discard that names no `txid` changes nothing.
  - A fee bump that fails to negotiate changes nothing once a candidate is
    signed.
- **Settled-snapshot gate, baseline, and unattributed drift.** Reconciliation
  runs in Phase 2 strictly after `EventCommit::release()` under the writer
  lock, only when:
  - the background index scan has completed (`index_ready`),
  - both `lightning` and `onchain` wallets have synced strictly after
    `wallet_started_at_secs`,
  - `uncounted` is `false` and no `Closing`, `IncomingPayment`, `Outgoing`,
    or `Splicing` `PendingPart` is present,
  - no pending outbound HTLCs and no `Negotiating` on-chain send exist,
  - no `Unpriced` entry and no corrupt row or corrupt checkpoint metadata are
    present, and any legacy `pending_delete` map is empty.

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
- **Event-hook errors, corrupt rows, and post-commit checkpointing.** Activity
  hooks run in Phase 1 (`EventSink::on_event`) before the engine producer
  commits its own state, and during the one-shot startup drain of any legacy
  `("", "", "events")` key. For live `PaymentReceived`, `OnchainWalletSynced`,
  and `ChannelClosed`, Phase 1 writes newly settled `lr_<claim_id>`,
  `od_<payment_id>`, `ab_<txid>`, and `cc_<channel_id>` rows with
  `finalised: false` (using the skimmed fee carried on `PaymentReceived` and
  CAS refresh on live `od_`, `ab_`, and `si_` rows), so an over-limit
  checkpoint cannot fold an uncommitted row before its producer commits;
  Phase 2 flips `finalised: true` after `EventCommit::release()` (and startup
  post-scan finalisation completes any crash-left committed rows). A transient KV I/O or node-read error in
  Phase 1 returns `EventSinkError::Transient`, causing the engine producer to
  back off and retry without advancing engine state; a permanent error closes
  `/events` subscribers (`503`) independently while Phase 2 stays alive and
  inbound receives continue. A corrupt existing activity row, corrupt close-tx
  metadata, or corrupt checkpoint metadata is passed over without overwriting
  bytes, sets `corrupt_rows_present = true` (suspending `un_` reconciliation),
  and leaves payments running. Bounded atomic pruning (`PRUNE_BATCH = 50`,
  `Settings::max_activity_entries` default `10_000`, minimum `50`, removing
  folded rows, companion `close_txs_<channel_id>` metadata, and updating
  `checkpoint` in one `BatchKVStore::write_batch`) and legacy
  `resume_pending_delete` recovery run in Phase 2 strictly after
  `EventCommit::release()` (and `resume_pending_delete` at startup before the
  legacy drain).

### Events

The stream (`Changed` and `HeldPart` in `crates/api`) gains these events:
- `channel_closed`: a channel closed, carrying how (Closing the channel).
- `onchain_received`: a deposit (Addresses and deposits) is first seen, or
  confirms. Send change, close payouts, claims and sweeps still change
  `/balance` but do not raise `onchain_received`, so the wallet's own channel
  or send activity does not wake subscribers watching for external deposits.
- `splice_in_started`: a splice-in is negotiated and signed.
- `splice_in_held`: coins are held over the splice-in fee-rate limit or the
  splice-in fee share, carrying the held part as a snapshot when the hold
  began. Raised once per hold, not once per block. A hold is its reason and
  the coins it holds (for `fee_over_share`, those worth more than their input
  fee). A new hold begins when either changes, or when the same coins are held
  again after any other decision on them, such as a moment with no usable
  channel or a splice-in that failed. A `fee_over_limit` hold holds every coin
  decided on, so a fee change that leaves the estimate over the limit begins
  no new hold. Under `fee_over_share`, a fee change that moves a coin across
  its input fee changes the held set, so it begins a new hold if the new
  decision is still `fee_over_share`. The wallet's estimate changes only when
  LDK Node refreshes
  it, every 600 s (External evidence), so a refresh adds at most one event.
  The event's fields are a snapshot of the part when the hold began, not a
  live value. A later estimate or fee shows in `/balance`, the one live
  number, which a client re-reads (spec 01, Events). The wallet keeps the last
  hold in memory only, so a hold still in place across a restart is raised
  again at the first decision after the start that holds its coins, a repeat
  spec 01's at-least-once delivery allows. That event carries a fresh snapshot
  of the part at that decision, which may differ from the one raised before
  the restart. The event reaches only a client subscribed when it is sent. The
  first decision can come before any client can subscribe (for the daemon,
  before the API serves), or a client can subscribe just after the event is
  sent. Either one reads the hold from `/balance`. A client already subscribed
  hears it, such as when the LSP reconnects late. The first decision then
  comes at the next trigger after the reconnect, such as a new block or a
  deposit, since a reconnect is not a trigger.
- `splice_in_confirmed`: a splice-in has locked, and its coins are spendable.
- `splice_in_failed`: a splice-in failed, with why. Its coins are decided on
  at the next trigger once they are free: at once for a round never signed,
  and for a signed round once LDK Node retires its owner, which can take 6
  blocks (Failure modes). Beyond LDK's negotiation failure reasons, the wallet
  raises `abandoned` (a signed round LDK dropped before broadcast),
  `conflicted` (a channel close, or a conflicting spend confirmed 6 blocks
  deep, invalidated a signed round), `contribution_mismatch` (the built
  contribution did not match what the wallet decided, refused before locking
  inputs or committing to LDK), `interrupted` (an unsigned record orphaned
  across a restart), and
  `superseded` (a sibling splice round locked and superseded an unconfirmed
  round). A negotiation failure is raised once LDK has saved it, so a crash
  cannot bring the round back (External evidence).
- `onchain_payment_bump_failed`, `onchain_payment_confirming`,
  `onchain_payment_confirmed`, `onchain_payment_conflicted` and
  `onchain_payment_failed`: a send changed state, signed a replacement
  transaction, or had an async splice fee bump fail. `onchain_payment_failed`
  is raised when a send is recorded as `failed` (Records and restarts), which
  can be long after LDK reports the failure. A failed bump leaves an
  already-signed send in `confirming` and raises `onchain_payment_bump_failed`
  (carrying the failure reason and the failed id as `bump_id`) when LDK
  reports `SpliceNegotiationFailed`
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
queues the sync's event (External evidence), so a decision on an event queued
earlier can already read the deposit and raise its `splice_in_held` or
`splice_in_started` before the deposit's `onchain_received`.

### Closing the channel

- A close leaves the LSP, or gets the funds out when the LSP does not answer.
  It is not a way to sweep the balance: a splice-out is (Motivation). The
  library offers a cooperative close and a force-close, each naming the channel,
  or taking the only one.
- A cooperative close needs the LSP connected. The LSP funded the channel, so
  it pays the closing fee. The wallet's output goes to the on-chain wallet, to
  the script the wallet committed to when the channel opened. The funds are
  spendable on chain once the close confirms, and the next receive opens a new
  channel.
- A force-close does not need the LSP. It broadcasts the wallet's own
  commitment, so the wallet's funds are locked for the LSP's `to_self_delay`,
  and it needs confirmed on-chain coins for its fee (spec 00, Channel type:
  zero-fee commitments).
- A cooperative close is refused while any splice of the channel, the LSP's
  included, has not locked, and while the LSP is offline. It waits up to 10 s
  for a buy or the start of a splice to finish. A force-close waits for
  neither, so that it cannot be held up by the LSP.
- A close already under way is reported as such, without asking the LSP
  anything.
- A force-close is refused on a store whose freshness is not proven (spec 06,
  Closes the user asks for).
- A cooperative close the LSP does not finish ends in a force-close. The event
  that reports the close names how it actually ended.
- While a force-close or a claim of an HTLC cannot broadcast for want of
  confirmed coins, the balance reports an advisory deposit estimate (Failure
  modes): the least that lets it broadcast, the amount that broadcasts it at
  the rate the close and claim planner would reach, and the unconfirmed coins
  already arriving. The planner decides whether a claim needs coins at all, and
  closed-form weight and fee arithmetic sizes the deposit. The inputs are open
  bump claims, the channel monitor, fee estimates and eligible coins, so the
  figures are the same before and after a restart. When several claims wait at
  once, the least amount covers only the first.
- Before a force-close commitment confirms, the estimate counts the inbound
  HTLCs whose preimage the wallet holds: they add to the commitment's weight,
  price it urgently and let it exceed the fee limit by their share, as in the
  close planner, and the recommended amount also holds back the fee of their
  later claim.
- A force-close made while the channel's open or latest splice is unconfirmed
  cannot confirm until that transaction does (spec 00, Failure modes). The
  reported deposit still estimates what its child transaction needs, counting
  the fees of the unconfirmed splice rounds it replaces (Failure modes).

### Records and restarts

- All operations on an on-chain send (`POST /onchain-payments` and
  `POST /onchain-payments/{id}/bump`) are serialised per `id` across the read,
  request comparison, record write and LDK call, so concurrent requests or
  bumps for the same `id` cannot race a read-modify-write on
  `onchain_payments/<id>` (External evidence).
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
  (LDK Node reports a failure only once LDK has persisted it, and live settling
  otherwise waits until every round is beaten 6 blocks deep). A new `id` can
  then make another request, and repeating the same `id` tries again unless a
  late `SpliceNegotiated` of a losing round has turned the send `conflicted`.
- The wallet records each send and each splice-in before LDK sees it:
  - its `id`;
  - LDK's `user_splice_id` for a splice (a new one for each retry of a failed
    splice-out, with those before it kept), or a caller-supplied durable
    operation ID `(id, version)` for a direct send or direct bump;
  - for a send, the complete immutable request (`address`, `amount` or `all`,
    either the priority or the named rate with its `below_estimate`) for
    retry-equivalence checks, plus the estimate the attempt was made against,
    from which and the request the rate follows (both returned by
    `GET /onchain-payments/{id}`, spec 01). A retry at another priority is
    another request;
  - the amount the splice adds or removes, and its fee, once LDK has built the
    contribution.

  A record written before LDK's call means a crash between the two leaves a
  record LDK never saw, never the reverse.
- **Direct on-chain sends and direct RBF bumps**: upstream LDK Node's
  `send_to_address`, `send_all_to_address` and `bump_fee_rbf` broadcast the
  signed transaction before returning its `txid` to the caller (External
  evidence), which would let a crash in between look unsigned on restart and
  allow a duplicate send on retry. Instead, direct sends and direct bumps use
  a prepare-persist-broadcast flow in `crates/ldk-engine` (`tender-ldk-engine`,
  Boundaries & constraints):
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
  and raises `SpliceNegotiated` for it (External evidence). Were such a round
  missing from the record and confirmed, a paid send would read as
  `conflicted`, and the merchant could pay again. So the wallet matches a
  round to its send by `user_splice_id` alone. An attempt keeps one id across
  LSP replacements, while each fee bump requested by the wallet allocates a
  fresh `user_splice_id` stored in `bump_splices` (capped at 64) alongside the
  initial and replaced ids. The latest of them is the send's `bump_id`, which
  the answer to the bump's `POST` names.
- A signature overrides a failure recorded for the same attempt, since the
  transaction may be broadcast. A failure never overrides a signature.
- The record keeps the `user_splice_id` of every attempt a retry has replaced.
  A late signature of one is a version of the send like any other, which ends
  the retries, and is logged as an error, since the send may pay twice. A late
  failure of one never ends an attempt LDK still has.
- **One rule ends a splice-out attempt: settling the send.** LDK's own reports
  are not enough (External evidence):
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
  - LDK Node follows a spend no further than 6 blocks deep (External
    evidence), so only a deeper reorg could change its answer, and it would
    not report one;
  - LDK has nothing left that could sign;
  - a read and a retry ask LDK Node themselves, so the set decides only when a
    record is brought up to date, never what is shown or allowed.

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
  only. `bump_onchain` also materialises unrecorded signed rounds in the same
  atomic write that persists a splice bump id, once it verifies a `Negotiated`
  candidate on a usable channel (and logs an error if a materialised round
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
- Once a splice-in is signed, the wallet records its `txid`, and on each fee
  bump adds the new one, with the amount and fee LDK reports for that `txid`.
  Once a send is signed, and on each bump, the wallet appends that version's `txid`, and its
  fee and rate if LDK lists them, to the record without overwriting earlier
  versions, so whichever version confirms still matches the send. It does so
  before it acknowledges LDK Node's event. The store records immutable intent,
  signed versions and pre-signing failure (`failed`), never a final `confirmed`
  or `conflicted` state. Whether a signed send is `confirming`, `confirmed` or
  `conflicted` is derived on read from the node's current chain view and
  pending splices (including external splice-outs tracked by `crates/ldk-engine`
  across later splices and channel closes, Boundaries & constraints), over the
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
  requests (spec 04) and once it has handled the events LDK Node queued before
  the stop, the wallet reconciles its records with the channel's pending
  splices and LDK Node's prepared direct-send records:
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
    for it. That leaves it unsigned, with one exception (Failure modes). The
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
    (Failure modes).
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
  (spec 00, External evidence).

### The CLI

- `tender address` prints a new address.
- `tender pay <destination> [amount | all | --all] [--fee-priority
  <low|medium|high> | --fee-rate <sat/vB> [--below-estimate]] [--id <id>]
  [--send-anyway]` takes a BOLT11 invoice, a Lightning Address or LNURL (spec
  01, The API) or an address. The library parses which one it is. The amount is
  in millisatoshis, and `all` and `--all` are the same. For an address the CLI makes
  the send's `id` (unless `--id` is given), prints it, and follows the send
  until it is `confirming` or `failed`, printing the `txid`, the fee in sat,
  and the rate and estimate in exact sat/vB. A rate is a decimal in sat/vB,
  such as `0.5`. Under 1 sat/vB, a send left `confirming` also prints that it
  may not relay on every node and can be bumped, and one that failed as
  `counterparty_aborted` prints that the LSP may not accept the rate.
- `tender bump <id> <sat/vB>` subscribes to `/events`, reads the send, and
  posts `/onchain-payments/{id}/bump`. It prints the replacement when returned
  immediately, otherwise waits on `/events` for a new `txid`, a terminal
  state, or `onchain_payment_bump_failed` with the `bump_id` the `POST`
  answered with (by the send's path where an older daemon names none). It
  re-reads on `lagged` or stream
  end and exits non-zero if unchanged, so it does not keep waiting on an ended
  or lagged stream, while still waiting on an open stream until the bump
  settles or Ctrl-C. On an ambiguous transport error after sending it reads
  the send instead of re-posting.
- `tender balance` prints each pending part with its reason, and the deposit a
  waiting close needs.
- `tender close` closes the channel and follows it until it is closed
  (spec 01, Closing a channel).

## Failure modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| A splice-in's negotiation fails (the LSP disconnects or aborts) with no candidate signed | `splice_in_failed` with why. The coins show as pending again and are spliced in at the next trigger | The wallet's, on chain. LDK Node frees the coins' reservation when LDK discards the contribution (spec 00, External evidence) |
| The built splice-in contribution mismatches what the wallet decided | `splice_in_failed` with `contribution_mismatch` once. LDK locks nothing and commits nothing, no record is left behind, the event loop keeps running, and the coins are decided on at the next trigger | The wallet's, on chain |
| A signed splice-in round is abandoned by LDK before broadcast | The candidate leaves the record. With none left, `splice_in_failed` with `abandoned`, the record is removed and its freed coins are decided on at the next trigger | The wallet's, on chain |
| A sibling splice round locks and supersedes an unconfirmed splice-in | `splice_in_failed` with `superseded` once no candidate is left, and its record is removed. Coins it signed that the winner does not spend stay locked until the winner is 6 blocks deep (row below), then are decided on at the next trigger | The wallet's, on chain |
| A sibling round, a fee bump or the LSP's own splice, replaces a signed splice round and locks (known limitation) | Coins of the replaced round that the winner does not spend stay locked until the winner is 6 blocks deep, about an hour. Until then they are missing from `pending`, with `uncounted` true while no other splice-in is in progress (row below). LDK Node keeps their lock to LDK's reorg depth (`ANTI_REORG_DELAY`, 6): the replaced round carries this node's signatures, and a one-block reorg can let it confirm instead, so releasing the coins earlier could double-spend them | The wallet's, on chain |
| The wallet's splice locks at one confirmation, a reorg removes it and LDK closes the channel, and a fee-bump round that spends none of its coins, or another spend of the old funding, confirms instead (known limitation) | The coins only its rounds spent, the dead splice's and every losing fee bump's, stay locked, missing from `pending`, with `uncounted` true while no other splice-in is in progress (row below). Nothing releases them. LDK Node keeps a signed round's coins until a confirmed transaction spends one of them, since releasing them while a round can still confirm could double-spend them, and here none ever does. The lock removed the splice-in's record, so its `si_` entry names the dead splice and finalises `conflicted`, whichever round confirmed | The wallet's, on chain, unspent |
| The LSP fails the wallet's splice after sending its `commitment_signed` | LDK closes the channel (External evidence). The splice's coins stay locked, missing from `pending`, with `uncounted` true while no other splice-in is in progress (row below), until the close is 6 blocks deep, because the round may already carry this node's signatures, and LDK keeps committed funding reserved until then | The wallet's, on chain, if the close confirms on the old funding. If the LSP broadcasts the splice after the close and it confirms, they are in the closed channel's new funding, which LDK's monitor adopts once it is 6 blocks deep |
| Coins stay locked by a dead round (rows above) while another splice-in is in progress (known limitation) | While the later splice-in is negotiating with no LDK candidate yet, the locked coins are counted in `pending` as part of it. Once it has a candidate, they are in neither number and `uncounted` is false. The balance flags these coins only while no splice-in candidate is live | The wallet's, on chain |
| The balance falls between sizing a send of everything and sending it | The send is refused as over the limit, or for no route. Preparing again sizes it anew | The wallet's |
| A send of everything is under the service's minimum, or the routing-fee limit leaves nothing | Refused before an invoice is asked for, naming the minimum or the limit | The wallet's |
| The daemon restarts while a splice-in or send is negotiated | Once LDK reports nothing pending for the `id` across its channels and queued events, and for a send LDK Node has no round that may still confirm, a send is `failed` with `interrupted` (with LDK's reason if LDK Node had queued its failure) and a splice-in removes its record and raises `splice_in_failed` with `interrupted`, deciding on its coins again at start. A splice-in whose failure LDK still holds raises it with LDK's reason once that event is handled, and counts as negotiating until then | The wallet's. Nothing was signed |
| A channel closes once a splice's signatures can leave, and the daemon restarts while LDK's `SpliceNegotiated` is still inside `ChannelManager` (known limitation) | `splice_in_failed` with `interrupted`, although the splice can still confirm. The later event finds no record and raises nothing | The wallet's |
| A send is recorded as `negotiating` and LDK never got it, with the daemon still running, because the write returned an error though the store kept it, or LDK refused the splice and recording that failed | The send stays `negotiating` until it is next settled, at the latest at the next start, and is then `interrupted`. A `POST` with its `id` settles it and tries again. Until then any other send answers `409`, and no splice-in starts | The wallet's. Nothing was signed |
| The daemon restarts after a splice is signed, before it locks | Reconciled: the splice-in or send resumes in `confirming` | The wallet's, in the channel once it locks |
| An on-chain sync reads a backend that has not seen the wallet's broadcast splice yet (a load-balanced Esplora whose replicas lag), evicting it | Its spent coins are listed again, still locked. `uncounted` is falsely true while the splice has locked and its coins are listed that way, until a later sync makes the splice canonical again. A sync in the same second as the eviction does not do that (External evidence) | The wallet's, in the channel once the splice locks. The coins stay locked meanwhile |
| The daemon restarts while a locked splice is evicted that way | The coins stay locked across the restart, because the splice's round is on record as their owner until it is 6 blocks deep (External evidence). `uncounted` stays falsely true as above. After a lost record `tenderd` also warns, falsely, that the coins are held | The wallet's, in the channel |
| A store write of the wallet's lock owners, of the locks an owner change moved, or of the wallet's pending changes before a retirement fails or is abandoned (known limitation) | LDK Node stops itself, as it does for a payment write whose outcome is unknown: after it no lock moves, no coin selection starts, and a selection that was running keeps its locks, since the write may have landed. The next start reads the owners again. A store fault that persists stops every start | The wallet's. Each coin keeps the lock the last completed write gave it |
| A store read of the lock-owner record or of its marker fails at start | The node does not start. The build fails with `BuildError::ReadFailed`, nothing is written and every lock stays. A supervisor's restart tries again, and a store fault that persists stops every start (External evidence) | The wallet's, on chain, and in the channel |
| The lock-owner record is lost: deleted beside its marker, damaged, or holding an `Owner` variant the running revision does not know, as after a rollback (known limitation) | LDK Node rebuilds it from the locks, each locked coin held for a reason unknown, and splices work again from that start. The rounds LDK lists get their coins back and can be signed, as can their fee bumps. `tenderd` warns at each start while this applies, saying at the rebuild why the record was lost, and `uncounted` is true while a held coin is unspent. A held coin is unlocked only once a transaction spending it is 6 blocks deep, which for some never happens: a reservation or negotiation the restart dropped (the likeliest), a round signed and then abandoned, a live round abandoned after the rebuild, a coin of a replaced round that the promoted one does not spend, a round of a closed channel that never confirms, a promoted round that never confirms, a failed channel open, or a lock whose owner was never written. A coin held for good stays held through later rollbacks. A force-close does not spend a held coin to pay its fees (spec 00, Zero confirmations, and whose trust it is) | The wallet's, on chain. For a coin a promoted splice spends, the funds are in the channel. Spending a held coin from the seed while a signed round can still confirm can invalidate the channel's funding |
| The lock-owner record and its marker are both gone, or the record decodes but does not cover the locks: an older version that keeps no record ran on the store and locked coins in between, or damage changed an outpoint and nothing else (known limitation) | Nothing detects either. The start can free the coin of a promoted splice that has yet to confirm, so that another spend of it can invalidate the channel's funding (External evidence) | The channel's funds, both sides' balances, are at risk if the coin is spent again |
| The LSP's LDK Node, on a revision with the lock-owner record, stops cleanly while its LSPS2 buy loop or its broadcast loop is inside any armed write: the lock owners or the locks an owner change moved, for a splice it serves or a channel open it broadcasts (LSP-side, and unreachable for the wallet, which does not serve buys or open channels) | The stop drops the write mid-flight, so the node records an unknown outcome and fail-stops. That `Node` object cannot start again (External evidence). The store is left as a crash at that point leaves it, and a rebuild, which every process start is, recovers. The wallet's own node reaches the same end only through a write slower than its stop waits (5 s for owner retirement, 30 s for the event handler; External evidence), so `tenderd` exits 74 instead of 0 and the restart recovers | The LSP's, on chain, locked as the last completed write left them |
| A sync drops the parent of a coin the wallet signed into a splice from its view between the signing and its record, or before a start adopts the splice | The record takes every coin LDK Node signed, whatever the view says, so the coin stays locked until the splice or a conflicting spend is 6 blocks deep (External evidence) | The wallet's, in the channel once the splice locks |
| LDK reloads an older signing session for a coin the wallet has since committed to another channel or a channel open (unreachable while the wallet has one channel and does not open any) | LDK Node checks every input against the other owners again, refuses to sign and cancels the splice, so no second spend leaves the node. The coin stays locked by both owners until both have retired (External evidence) | The wallet's, on chain |
| A splice round's promotion is queued in LDK's deferred monitor updates as the channel force-closes, and the wallet reads the monitor while it flushes | LDK Node reads the monitor's funding before and after the outputs it watches, and keeps the round's coins locked if the funding moved, until the winning round is 6 blocks deep (External evidence) | The wallet's, on chain |
| A send under 1 sat/vB reaches nodes whose minimum relay fee rate is higher, or a mempool whose minimum has risen above it | The send reads `confirming` and may never confirm. A splice-out holds the splice slot, so receives that need new inbound and further sends are refused until the user bumps it (Bumping, above) or it confirms | The wallet's, in the channel or in its coins |
| The chain backend refuses LDK's fee bump of a closed channel's sweep: its relay policy asks for more than LDK's 253 sat/kW on top of the old fee, a fee spike raised its mempool minimum, or it counts the fee of an unconfirmed spend of the sweep's own output | Nothing changes in the balance: the closed channel's funds stay behind `uncounted` until a sweep confirms, as for any sweep. LDK records the replacement before broadcasting it and is never told of the refusal, so it rebroadcasts the replacement, not the original, at each new block, and bumps from the replacement's fee. LDK Node's own report names a refused replacement as the latest spend meanwhile (External evidence; Open questions) | The wallet's. The original or a replacement confirms and pays the wallet, and the sweeper then records that transaction as the spend |
| Fees are above `MaxSweepFeeRate`, above `MaxSweepFeeShare`, or uneconomic for a closed channel's released outputs | LDK's sweeper defers fresh and orphaned outputs without invoking `get_change_destination_script()` or rewriting its store every 30 s, while still persisting `best_block`, confirmations and pruning. Small outputs over `MaxSweepFeeShare` or unable to cover their fee and dust are excluded individually during marginal admission so they do not hold back larger sibling outputs, and live `PendingFirstConfirmation` respends take precedence over deferred outputs. A deferred fresh output stays in `closing` (`unlock_height` null, `uncounted` false for a known, unlisted channel) with `held` naming `fee_over_limit`, `fee_over_share`, or `uneconomic`; an orphaned output left behind by a partial confirmation stays behind `uncounted`. Sweeps automatically once fees fall within policy or immediately on restart with raised limits (External evidence) | The wallet's, on chain in outputs only it can spend |
| Fees rise while a sweep of several outputs is unconfirmed, past `MaxSweepFeeRate` or past what some of them are worth (known limitation) | LDK keeps every input of the live `PendingFirstConfirmation` batch, bumping up to `MaxSweepFeeRate` (25 sat/vB by default) and rebroadcasting the last signed transaction unchanged once capped, never blocked by `MaxSweepFeeShare`. Smaller inputs in the batch can therefore cost more than their value up to `MaxSweepFeeRate`, and if mempool minimums rise above `MaxSweepFeeRate` the capped transaction can be evicted until fees fall enough for periodic rebroadcasts to be re-accepted or the user restarts with a higher limit. Funds remain behind `uncounted` until a sweep confirms (External evidence) | The wallet's, less the fee |
| Rare sequential two-channel fee spike: Channel A's released sweep is held under `MaxSweepFeeRate` or `MaxSweepFeeShare`, a new Channel B opens and force-closes with a claimed inbound HTLC, and the on-chain wallet holds zero confirmed BDK coins (known limitation) | `CloseBumpExecutor` needs confirmed BDK coins to fund Channel B's commitment and HTLC claim and cannot spend Channel A's unswept output while `OutputSweeper` holds it. `/balance` surfaces both `close_needs_coins` and Channel A's `closing` `held` reason simultaneously so the operator can either deposit confirmed on-chain coins or restart `tenderd` with a raised `--max-sweep-fee-rate-sat-per-vb` (and/or `--max-sweep-fee-percent`). Automatic `CloseBumpExecutor` to `OutputSweeper` runtime policy bypass is deferred so `SweepFeePolicy` stays static and avoids runtime bypass hazards (uncapping live RBF burns, 2,000 sat/vB fee escapes, multi-input burns above 100%, TOCTOU races between coin checks and sweeper ticks, and coupling `ChainSource` into `OutputSweeper`) | Channel A: the wallet's, on chain. Channel B's claimed inbound HTLC: at timeout risk if neither confirmed coins nor a raised sweep limit are supplied before its CLTV expiry |
| A prepared direct send or bump is replayed while one of its inputs is locked, as by a splice that has since taken the coin | LDK Node restores any missing payment record and reports the broadcast as skipped. A send already in the wallet's view is held back from new-tip rebroadcasts while any input stays locked and resumes at the first tip after the unlock; one not yet in the view is retried at the next startup if the lock has cleared by then | The wallet's |
| The daemon crashes during a direct send or direct bump after LDK Node signs and persists it, before Tender records `txid` (including between BDK changeset persist and `onchain_tx_records/` / `pending_payments/` write) | Reconciled at start through the durable operation ID. `txid` is appended, `broadcast_prepared_onchain_tx` re-applies any missing BDK/payment/tracker records and queues broadcast (restoring evicted-send protection and tip-change rebroadcast), and the send resumes in `confirming`. It is never marked `interrupted` or retried as a duplicate | The amount is the recipient's once the transaction confirms. The rest stays the wallet's |
| LDK Node's `prepared_onchain_txs` record for an unrecorded direct send is corrupt | Startup repair, event loop and other-`id` duplicate scans log a warning and pass over it (leaving the send untouched and never marking it `failed`). `GET /onchain-payments/{id}` and same-`id` `POST` answer `500`. LDK Node may still rebroadcast the transaction if it had already been applied to BDK, and because the duplicate scan skips it, a new `id` to the same address and amount is not flagged | Custody unaffected. Sending under a new `id` while the corrupt record's transaction may confirm can pay twice |
| A direct send or direct bump is requested after any close while the closed channel is still unresolved (known limitation) | Refused with `503` (`channel-unusable`) while no channel is listed and `lightning_balances` is non-empty. LDK Node checks its monitors again before it signs, which catches a close since the daemon looked (not one that lands after that check). The refusal lasts: through `to_self_delay` after a holder force-close, while any HTLC remains unresolved on the closed channel's monitor, or until 6 confirmations after a cooperative or counterparty close. Once outputs release to `OutputSweeper`, direct sends succeed even while `OutputSweeper` tracks confirmed sweeps for 4,038 blocks. If a used zero-conf channel closes and its funding never confirms, `ClaimableOnChannelClose` never clears, so direct sends stay refused until a new channel opens | The wallet's. Confirmed coins stay available to pay force-close anchor and HTLC claim fees |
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
| A closed channel's claim stays open, such as a close that does not confirm or an HTLC the wallet sent that has not reached its expiry | No deposit is spliced in, and with a usable channel `pending` shows the confirmed coins as `waiting` | The wallet's, on chain |
| Deposits keep confirming less than 6 blocks apart while some bought invoice is always open | Each new deposit restarts the wait, so none is spliced in, and `pending` shows them as `waiting`. A shop with steady deposits and large receives can reach this unprovoked. Someone sending it a coin every few blocks can cause it, at the cost of the coins | The wallet's, on chain |
| A bought invoice's caller goes away before getting it | Coins wait for an invoice no one can pay, until it expires or the wait ends at 6 confirmations | The wallet's, on chain |
| A bought invoice is paid while the wallet's splice is unlocked: after the wait's end at 6 confirmations, or after its expiry, which LDK allows for 2 hours | The LSP holds the payment, then forwards it if the splice locks in time, or fails it back and the payer can retry | The payer's until the LSP forwards it |
| A send's negotiation fails | `failed` with why. A `POST` with the same `id` tries again, unless LDK still has it or a round of it may still confirm (rows below) | Nothing moved |
| LDK reports a send as failed though the wallet's signatures left: the process dies after sending them and before LDK persists its channels, or the LSP commits and closes, and the channel is then force-closed | `confirming`. `confirmed` if its transaction confirms. If the close does, `conflicted` at its first confirmation, then `failed` (with LDK's failure reason if reported since the start, else `interrupted`) once it is 6 blocks deep. A `POST` with the same `id` is `409` until then. A client that sends again under a new `id` before then can pay twice | The amount is the recipient's if the transaction confirms, else the wallet's |
| A channel closes on a splice-out the LSP signs first, after the monitor update that holds the round is queued and before it is written | Stays `negotiating` while running until the monitor write finishes (turning it `confirming`, then as the row above) or a persisted failure arrives or a round is beaten 6 blocks deep. LDK sends the wallet's `tx_signatures` only after the monitor update is persisted, so a restart before that write either resumes `negotiating` from the persisted `ChannelManager` or settles `failed` (`interrupted`) for good | As the row above |
| The LSP stalls a splice-out for good (known limitation) | The send stays `negotiating`, or `confirming` once the LSP has committed, across reconnects and restarts. It cannot be cancelled once LDK has the wallet's signatures. Other sends, splice-ins and receives needing inbound wait. Only a force-close ends it, which `tender close --force --yes` makes. The send is `failed` at once if the LSP had not committed, else as two rows above. A cooperative close is refused while the splice has not locked | The wallet's, in the channel until a round confirms. The LSP is trusted for liveness |
| A splice locks at one confirmation, a later send spends its output, and a reorg removes the splice, on which LDK closes the channel. Another spend of the old funding then confirms. Or a zero-conf funding that a send spends never confirms (known limitation) | The funding the send spends never exists, so nothing can confirm for it or against it. It stays `confirming`, or `negotiating` if its signatures never showed as sent, for good. Its `id` answers `409` for good, and it holds nothing else back once LDK has dropped the splice. Once the user verifies independently on chain that the superseded funding was spent by another confirmed transaction (an absent confirmation alone does not prove it will never confirm), the user may send again under a new `id` | The recipient got nothing. The amount is still part of the balance of the channel LDK closed. A zero-conf funding that never confirms is as spec 00's Failure modes say |
| The blocking task asking LDK for a splice panics after LDK accepted it, and before the wallet queries LDK the channel persists a resumable round, drops it in memory without persisting the failure, and the process crashes (multi-fault edge case) | Live settling sees no accepted mark, pending id, candidate, or round, so it records `failed`. A retry under the same `id` or a new `id` can pay a second time if the crash restores the earlier round and it confirms | At risk: up to the send's amount (the recipient can be paid twice if both the restored round and the retry confirm, and otherwise the funds are the wallet's) |
| A send bid low sits unconfirmed | `confirming`. Further splices and receives needing inbound are refused until it confirms and locks. `bump` replaces it. The wallet cannot CPFP it, because it does not own an output of a splice-out, and the new funding is spent only by a TRUC commitment, which BIP 431 forbids an unconfirmed v2 parent (External evidence) | The amount is the recipient's once a version confirms. The rest stays in the channel, the wallet's |
| An `all` splice-out sent below estimate is later bumped (channel-only RBF) | Refused with `422` (`bump-insufficient-funds`), with no on-chain coins spent and the bump id popped from the record | The wallet's: the original splice stays `confirming` |
| Peer disconnects while a splice bump is queued in `quiescent_action` | LDK keeps the bump queued until reconnect. Another bump attempt answers `409` (`onchain-payment-bump-in-progress`), and `tender bump` waits (Ctrl-C stops waiting) | The wallet's: the original splice stays `confirming` until the bump negotiates and signs |
| LDK Node's `prepared_onchain_txs` record for a pending direct bump is corrupt | Startup repair, event loop and duplicate scans log a warning and pass over it (keeping `pending_direct_bump`). `GET`, `POST` and `bump` on that `id` answer `500` (`record-failed`) | Custody unaffected. Either the original or the prepared bump transaction may confirm |
| A splice the wallet signed never confirms | Its coins and the channel's new funding stay pending. The old funding is still unspent and both commitments are valid, so either side can close on the old funding (inference from BOLT 2, "payments must be valid for all splice transactions"). Once a close on the old funding confirms, a splice-out send moves to `conflicted` (`onchain_payment_conflicted`) and can no longer be bumped, and a splice-in raises `splice_in_failed` (`conflicted`) once the close is 6 blocks deep, while its freed coins wait as `no_channel` for the next channel | The wallet's, as of the old funding |
| The LSP is unreachable when a send needs a splice | `503`. Nothing is recorded | Nothing moved |
| A deposit is reorged out and its sender double-spends it, before the splice reaches the LSP's depth | The splice never confirms. Once the double-spend is 6 blocks deep, the wallet raises `splice_in_failed` (`conflicted`) and the splice's part leaves `pending` | Nothing of the wallet's: the deposit was never confirmed for it |
| The same, after the LSP has locked at its depth | The channel rests on a funding that will not confirm (inference, as spec 00's double-spend row) | At risk: the LSP's, for what the wallet spent of the deposit over Lightning. The LSP's depth bounds how deep a reorg this needs |
| The LSP and the wallet start a splice at once (quiescence tie) | Nothing. The LSP's goes first, and the wallet's waits for it | Unaffected |
| The wallet's records (`tender` namespace) are wiped, LDK Node's store kept | Detected at start: missing `tender / "" / schema_version` beside existing LDK state refuses startup (`TenderNamespaceMissing`, spec 04), blocking on-chain send retries until an explicit recovery action acknowledges ledger loss. Residual undetectable loss: selective deletion of individual `onchain_payments/<id>` keys while `schema_version` remains, or a full store wipe followed by seed-only restore | Custody of existing balances is unaffected, **but** losing `onchain_payments` is a payment-safety failure: reusing a prior `id` after ledger loss can trigger a duplicate on-chain payment, and absence of a transaction on chain cannot exclude a previously signed or in-flight payment (clients must never reuse prior `id`s after ledger loss without independent confirmation) |
| A splice-in or on-chain send record cannot be decoded | The node still starts and `/balance` still answers. Any request naming an unreadable send by `id` (read, retry or bump) answers `500` naming the record, blocking duplicate sends on an ambiguous record, and a live splice-in whose record is missing or cannot be decoded, or any undecodable splice-in record (which may be a negotiation not yet in `splice_details`), shows in `uncounted`, not `pending`. Unlocked-splice checks still read LDK's pending splices. The duplicate scan for requests under another `id` skips unreadable records | Custody unaffected. Ambiguous sends are blocked rather than retried |
| The LSP disconnects after receiving the wallet's `closing_signed` and broadcasts the cooperative close (traced in source, not reproduced) | LDK forgets its closing signature on disconnect and keeps listing the channel as closing while the on-chain wallet may already list the payout (External evidence). `uncounted` stays true while the channel is listed as closing so the payout is not double-counted | The wallet's, on chain once the close confirms |
| The wallet closes the channel by force, as LDK does when a payment it sent is past its expiry and the LSP is gone | The channel's funds leave `spendable_msat` and stay behind `uncounted` until a commitment confirms. The wallet broadcasts its own once it has confirmed coins to pay for it, and without any it waits for a deposit or for the LSP's commitment (spec 00, Channel type). Once the wallet's confirms, its output is `closing` with an `unlock_height` the LSP's `to_self_delay` away, then the sweep's coins as in the row below. Payments that were on the channel stay behind `uncounted`. If the LSP's confirms instead, it is as the row below | The wallet's. Spec 00's Failure modes say what is at risk while the close waits |
| The deposit estimate differs from what the close or claim planner needs (known limitation) | A splice round whose fee the wallet cannot calculate counts as paying none, so the estimate can be too low. Where a splice round's fee is so large against the fee limit that only a child with several inputs could replace it, no deposit may be asked. The estimate ignores the coins of a claim's own superseded bump and coins of a timeout claim that a preimage claim may take, so it can ask for a deposit the planner does not need. A live HTLC claim beside an uncovered sibling may take a deposit first. Several small unconfirmed deposits are summed before their input fees, so `covered_by_unconfirmed` can read true for one block. The planner enforces exact weights, fee limits and replacement floors regardless | The wallet's. No custody or fee-limit effect |
| The LSP closes the channel by force | `uncounted` until its commitment is six blocks deep. Then `closing` with no `unlock_height` (and `held` if deferred by the sweep fee limits) until LDK's sweeper spends the output, within about 30 s unless it waits for fees to fall (above). Then the sweep's coins in `pending`, which wait as `no_channel` for the next channel. `uncounted` clears once the on-chain wallet has the sweep confirmed. Payments that were on the channel are behind `uncounted` | The wallet's, on chain |
| The LSP's own transaction spends an output LDK's sweeper tracks, as it can when the wallet closed on a revoked state (or `tender recover` from another restored copy sweeps a deferred output; on the same node, `static_remote_sweep.rs:526` skips outputs the sweeper tracks) (known limitation) | Because `OutputSweeper` registers each tracked output with `Filter` at intake and handles `PendingInitialBroadcast` confirmations cleanly without panicking, it observes the external spend both before and after a restart. Until that spend confirms (or the sweeper builds its own), `pending_msat` still counts the output as `closing` (with any `held` reason). Once confirmed, it exits `closing`; for a counterparty spend that pays the wallet nothing, `uncounted` stays true until the transaction is 4,038 blocks deep, about four weeks, as LDK tracks the output that long (External evidence) | The LSP's on a revoked close; the wallet's on an external self-sweep |
| A channel closes, or a splice locks, while the balance is read | It is read again, up to three times in all. A channel that changes across each is left out of both numbers, with `uncounted` true, until the next read | Unaffected |
| A node on the route holds a send, or the LSP does not answer it | Its amount and fees leave `spendable_msat`. From the stuck-send threshold on it is `outgoing`, until it succeeds, fails, or LDK closes the channel for a payment past its expiry | The payment's: the payee's once it reveals the preimage, else the wallet's again |
| The wallet restarts with a send in flight | The send is `outgoing` at once, however young, as the wallet does not remember when it was sent | As the row above |
| LDK has released a closed channel's output, and its sweeper does not track it yet or the on-chain wallet has not synced it (known limitation) | The funds are in neither number and `uncounted` is false, for as long as LDK Node takes to handle the event, or until the next on-chain sync. It is longer if handling the event fails and is replayed. LDK Node does not expose anything that says so | The wallet's, on chain |
| The LSP closes the channel while coins wait to splice in | The coins wait as `no_channel` for the next channel | The wallet's, on chain |
| An activity hook hits a transient KV I/O or node-read error in Phase 1 or legacy startup drain | Startup drain fails before deleting the legacy `events` key. Live Phase 1 returns `Transient`, so the engine producer backs off without committing engine state or releasing `EventCommit`. While a lasting `Transient` error blocks the receive queue, settled-snapshot reconciliation in Phase 2 may observe a settled balance change ahead of the delayed `lr_` row and record a temporary phantom `Unattributed` entry until the transient error clears. Pruning and reconciliation never run before `EventCommit::release()` | Unaffected |
| An existing activity row, close-tx metadata record, or checkpoint metadata record is corrupt | The corrupt record is passed over untouched with a warning, `corrupt_rows_present` stays true to suspend `un_` reconciliation, payments keep running, and `Wallet::activity` surfaces an entry-level or page-level error | Unaffected |
| A late confirmed sweep or claim attaches after a channel close entry finalised | The `cc_` entry updates under the writer lock with the attached payout and fee, and adjusts the in-memory settled sum by the delta difference | Unaffected |

## Boundaries & constraints

### Ownership and dependency contracts

- The library owns:
  - when to splice in and what to splice;
  - fee-rate resolution, and the refusals above;
  - the wallet's records of sends and splice-ins;
  - reconciling those records at start.

  The decisions are pure functions in the core, over values the node shell
  reads. The daemon and the CLI translate.
- LDK owns the splice protocol, coin selection, coin reservation, and the RBF
  rules.
- The wallet relies on its forks for what upstream lacks (External evidence):
  - LDK Node:
    - a public funding-fee estimate;
    - a splice-in of an exact caller-chosen set of confirmed, unreserved coins
      (refusing if any outpoint is unavailable, so coins confirmed after the
      wallet's decision cannot enter unchecked, and verifying the built
      contribution against the caller's expected total, maximum fee and fee
      rate before locking inputs or committing to LDK);
    - a query (`splice_request_pending`) for whether LDK still tracks a splice
      request by `user_splice_id` in channel state or in `ChannelManager`'s
      pending events, on closed channels too, callable before `Node::start` so
      startup reconciliation does not drop an active splice-in;
    - an event when LDK Node discards a negotiated or signed splice round the
      wallet contributed to (channel closed, sibling superseded, confirmed
      conflict, or abandoned before broadcast), carrying its `user_splice_id`
      and `txid`;
    - a maximum fee rate the caller sets on every splice and bump;
    - the most a splice-out can send at a rate, a balance too low for one told
      apart from a splice refused for now;
    - pending splices on `ChannelDetails`;
    - a query (`has_open_bump_claims`) for whether any closed channel has an
      open anchor or HTLC claim worth funding from the on-chain wallet;
    - a setting (`Builder::set_close_bump_config` with `CloseBumpConfig`) that
      limits the rate of the wallet's force-close and claims, with the
      exception for payments to the wallet (spec 00, Fee limits);
    - a setting (`NodeBuilder::set_sweep_config` with `SweepConfig`) that sets
      LDK's static sweep fee policy (`MaxSweepFeeRate` and `MaxSweepFeeShare`),
      plus `hold: Option<SweepHoldReason>` on
      `PendingSweepBalance::PendingBroadcast`;
    - tracking external splice-outs' confirmation status, conflicts and reorgs
      across later splices and channel closes;
    - a query for the rounds of the splice-outs made under given
      `user_splice_id`s, each with whether it can still confirm, the status
      change event raised again once a competing spend is 6 blocks deep, and a
      splice-out it cannot follow cancelled before our signatures reach LDK;
    - a caller-chosen `user_splice_id` on every splice call and its events,
      with the contribution's amount and fee returned;
    - an event for each on-chain sync that changed the wallet's transactions
      or its chain tip;
    - the on-chain wallet's unspent outputs, with their confirmation status
      and lock state;
    - an on-chain wallet transaction's status by txid, confirmed conflicts and
      reorgs included;
    - the most a direct on-chain send can pay at a rate, and confirmed-only
      coin selection on direct sends;
    - read-only estimates of a direct send's fee, and of the amount and fee of
      a send of every coin or a splice-out of the most the channel allows, each
      pair read together;
    - a caller-supplied durable operation ID on direct on-chain sends and RBF
      bumps, persisting the operation-ID-to-transaction mapping before
      broadcasting (with lookup by operation ID and idempotent broadcast) so
      recovery distinguishes definitely-unsigned from signed or
      possibly-broadcast sends.
  - rust-lightning:
    - RBF eligibility decided per splice;
    - contributions only in splices their owner initiates.

  Both rust-lightning patches change what a node says to its peer (spec 00,
  Boundaries & constraints), so both ends run them.
- The wallet relies on the LSP to:
  - lock splices the wallet contributes to at a depth of one (at least one for
    safety);
  - accept RBF of them;
  - initiate its buys only in splices of its own.

### Constraints

- Every coin the wallet splices in is confirmed and worth more than its input
  fee, in a splice whose fee is within the splice-in fee share and that adds
  at least LDK Node's 546 sat dust limit.
- The wallet never closes the channel to make a send.
- Rates are integers: sat/kvB or whole sat/vB on a surface and sat/kWu in the
  core. There are no floats.
- A send that names its rate pays exactly that rate. One that does not is held
  to the limit.
- The wallet's splice depths are 0 inbound and 1 outbound. The LSP's inbound
  depth is at least 1.

## External evidence

### rust-lightning

Checked 2026-12-25 (and `closing_negotiation_ready` on 2026-12-26) at pinned
fork `b050555cf` (paths under `lightning/src/` unless noted).

- **Pending HTLCs before a commitment confirms** (checked 2027-01-02 at
  `32384f445`). `ChannelMonitor::get_claimable_balances` lists an offered HTLC
  as `MaybeTimeoutClaimableHTLC` and an inbound one without a known preimage as
  `MaybePreimageClaimableHTLC`. An inbound HTLC with a known preimage only adds
  to `ClaimableOnChannelClose`'s amount
  (`chain/channelmonitor.rs:3161-3209`). The fork's
  `unconfirmed_holder_commitment` reads the holder commitment from the open
  claim on the funding output, until a spend of that output is in the chain
  (`:3443-3474`, `chain/onchaintx.rs:756-774`). It reports the non-dust HTLC
  count, the inbound amounts with a known preimage, and the signed weight with
  a holder signature of maximal length (`chain/package.rs:682-696`). A later
  holder update is applied to the monitor but leaves the claim unchanged. A
  zero-fee channel queues no HTLC claim until its commitment confirms
  (`:4150-4161`). Its commitment carries a shared P2A output
  (`ln/chan_utils.rs:1953-1961`).
- **Claims precede delisting** (checked 2026-12-29 at `750a731ba`). When a
  channel monitor force-closes on its own, `block_confirmed` generates the
  holder claims (`chain/channelmonitor.rs:6104-6118`), queues
  `MonitorEvent::HolderForceClosedWithInfo` (`:4080-4087`) and registers the
  claims (`update_claims_view_from_requests`, `:6325-6328`).
  `ChannelManager` processes that event later to drop the channel. Inference:
  `list_channels` can still list a channel whose claims already exist.
- **Per-splice RBF compatibility.** Upstream `v0.3-rc4` (`ed992d1e0`) refused
  RBF whenever a channel's `minimum_depth == 0` or either splice depth is 0.
  In fork `b050555cf`, `is_rbf_compatible` (`ln/channel.rs:13733-13754`)
  refuses RBF only when the channel type requires `option_zeroconf`
  (`requires_zero_conf()`) or any negotiated splice candidate has effective
  `minimum_depth == 0`. Both sender (`can_initiate_rbf`, `:13796-13803`) and
  receiver (`validate_tx_init_rbf`, `:14549-14615`) check it; the receiver
  answers a refused `tx_init_rbf` with `tx_abort` (`RbfUnavailable`, `:14582`)
  without failing the channel. `rust-lightning` advertises `option_zeroconf`
  only as an optional init feature (`ln/channelmanager.rs:18831`) and does not
  propose a channel type with it. Inference: on a zero-conf-opened channel
  without the `option_zeroconf` channel type, a splice with nonzero depth at
  both ends can be RBFed while a zero-conf buy splice cannot.
- **Splice depths, wire fields, and contributions.** `splice_minimum_depth`
  (`ln/channel.rs:5230-5239`) takes the maximum of outbound depth (if local
  contributes inputs or outputs) and inbound depth (if peer does;
  `has_local_contribution` / `has_remote_contribution`,
  `ln/interactivetxs.rs:689-732, 2110-2115`), each side using only its own
  settings. Inference: a pure splice-out contributes an output, so the LSP's
  inbound depth applies. `splice_init` and `splice_ack` (`ln/msgs.rs:453-467,
  473-483`) carry no depth field; `funding_feerate_per_kw` is a `u32` cast
  unchecked via `as u32` (`ln/channel.rs:15875`). `validate_splice_init`
  checks no fee-rate floor (`ln/channel.rs:14291-14328`, inference from
  absence). Splice transactions are version 2 (`ln/interactivetxs.rs:334`).
  Fee estimates floor at `FEERATE_FLOOR_SATS_PER_KW = 253`
  (`chain/chaininterface.rs:373-390`).
- **Splice RBF increment** (checked 2026-12-31 at `79ba40fef`).
  `PendingFunding::min_rbf_feerate_above` (`ln/channel.rs:3455-3459`) is the
  larger of the last rate plus 25 sat/kWu and 25/24 of it.
- **Queued contributions and counterparty RBF.** `funding_contributed` queues
  contributions while busy (`ln/channel.rs:13891-14032`); without the fork
  setting, `resolve_queued_contribution` (`:14405-14450`) merges into the
  peer's `splice_init` (`:14452-14546`) or aborts with `Abort(FeeRateTooHigh)`
  (`:14431-14432`). With `ChannelConfig::contribute_only_to_own_splices`
  (`:14421-14425`), it returns `Ok((None, spliceable_balance))` on a fresh
  counterparty splice or counterparty-only RBF. On `tx_init_rbf` over a splice
  carrying a local contribution (`ln/channel.rs:14640-14760`), the receiver
  re-attaches its contribution adjusted to the new rate, keeping
  `user_splice_id` (`at_feerate`, `ln/funding.rs:1303-1315`;
  `contributions_form_suffix`, `ln/channel.rs:3405`; not blocked by
  `contribute_only_to_own_splices`, `:13757-13763`), and pays only its own
  output's weight (`compute_feerate_adjustment`, `ln/funding.rs:1187-1300`).
- **Splice weights and limits.** Initiator pays common fields (42 WU,
  `TX_COMMON_FIELDS_WEIGHT`, `ln/interactivetxs.rs:58`), new P2WSH funding
  output (172 WU), and old 2-of-2 funding input (384 WU), plus its own inputs
  (`estimate_transaction_fee`, `ln/funding.rs:482-530`;
  `ln/chan_utils.rs:115-150`). Default feature `grind_signatures`
  (`lightning/Cargo.toml:34-36`) saves 1 WU per P2WPKH input
  (`util/wallet_utils.rs:215-221`) and 1 WU on the funding input
  (`ln/funding.rs:519-526`), pricing a single P2WPKH splice-in at 868 WU
  (220 sat at 253 sat/kWu; ~218 vB, +~68 vB per extra input).
  `get_next_splice_out_maximum_sat` (`sign/tx_builder.rs:359-482`) keeps
  `MIN_CHANNEL_VALUE_SATOSHIS` (1,000, `ln/channel.rs:1055`) and a commitment
  output, holding no reserve on a zero-reserve channel (`:430-436`), and
  splices preserve zero reserve (`ln/channel.rs:2983-2990`).
- **Splice signing, persistence, and failure races.** The side with lower
  input value sends `tx_signatures` first, with the shared input counted as
  the initiator's (`ln/interactivetxs.rs:403-419, 1497-1507`).
  `SpliceNegotiated` waits for both `tx_signatures` or channel close and
  carries the local `user_splice_id` (`ln/channel.rs:10124-10179, 7911-7935`;
  `ln/channelmanager.rs:13124-13142`). A splice request waiting for quiescence
  is not persisted (TLV 65, `ln/channel.rs:17617`), while an
  `AwaitingSignatures` round is persisted with its contribution
  (`:3189-3222, 17548-17558`), listed in `splice_details` (`:3593-3607`),
  cannot be cancelled once signed or peer-committed (`:14196-14205`), and
  resumes across disconnect or restart (`:1843, 7865-7890`). A `tx_abort`
  after the peer's `commitment_signed` closes the channel (`:2121-2138`), and
  committed funding remains reserved until the close reaches 6 confirmations
  (`:7952-7954`). The background processor delivers events, sends peer
  messages, and then persists `ChannelManager`
  (`lightning-background-processor/src/lib.rs:1034, 1051, 1133-1145`), and
  `internal_tx_signatures` (`ln/channelmanager.rs:13066-13142`) queues
  `tx_signatures`, broadcast, and `SpliceNegotiated` without holding for
  persistence; a crash after sending `tx_signatures` followed by force-close
  sees `holder_tx_signatures == None` when the peer sent first
  (`ln/interactivetxs.rs:571-582`) and raises
  `SpliceNegotiationFailed(ChannelClosing)` (`ln/channel.rs:7911-7965`) for a
  round that can still confirm. `ChannelManager` drops an event only after the
  handler completes (`ln/channelmanager.rs:3700-3715`), and
  `splice_request_pending` (`ln/channelmanager.rs:5514-5557`) matches
  undelivered `ChannelReady` and `SpliceNegotiationFailed`, not
  `SpliceNegotiated` (which a force-close queues after `ChannelClosed`,
  `:4888-4918`). `DiscardFunding(Contribution)` is queued before
  `SpliceNegotiationFailed` (`ln/channelmanager.rs:3772-3787`). A refused
  splice returns an error without `SpliceNegotiationFailed` (`:7411-7414`). A
  reorg removing the last confirmation of a nonzero-depth funding closes the
  channel (`ln/channel.rs:13097-13113`). On `channel_reestablish` with
  `next_funding`, LDK sends `tx_abort`, retransmits signatures, or closes on
  conflicting `AwaitingSignatures` (`ln/channel.rs:11259-11326`). Cooperative
  close is refused while quiescent (`ln/channel.rs:15557-15563`).
- **HTLC limits, inbound/outbound states, and payments.**
  `ChannelDetails::next_outbound_htlc_limit_msat`
  (`ln/channel_state.rs:431-438`, `sign/tx_builder.rs:683-835`) is the wallet's
  balance less outbound HTLCs, peer reserve, and any commitment fee it must
  leave room for, lowered by the dust-exposure limit and the peer's in-flight
  cap (`:797-802`), and zero while the peer's maximum HTLC count is pending. It
  takes the minimum over fundings during a splice
  (`ln/channel.rs:15261-15282`), bounds first-hop liquidity in
  `CandidateRouteHop::effective_capacity` (`routing/router.rs:1935-1939`), and
  deducts earlier MPP parts (`:3012-3019, 3699-3710`), bounding the whole
  payment.
  `InboundHTLCStateDetails::AwaitingCommitmentToRemoveFulfill` (fork TLV 253,
  `ln/channel_state.rs:57, 75`; `ln/channel.rs:6668`) separates holding-cell
  `ClaimHTLC` entries (excluded from `outbound_capacity_msat`,
  `ln/channel.rs:5767-5780`) from `LocalRemoved(Fulfill)` (already in
  `outbound_capacity_msat`, `:5736, 5741-5743, 5782-5785`), avoiding the
  deferred `ChainMonitor` flush window
  (`lightning-background-processor/src/lib.rs:1149`). Outbound HTLCs leave
  `outbound_capacity_msat` while queued/offered (`ln/channel.rs:6799-6812,
  5746-5785`, states `AwaitingRemoteRevokeToAdd` / `Committed`, returning at
  `AwaitingRemoteRevokeToRemoveFailure`, `:461-488, 6750-6778`). `PaymentSent`
  fires on the first fulfilled part (`ln/outbound_payment.rs:2452-2474`).
  Self-made invoices add 3 blocks over their registered final CLTV delta
  (`ln/channelmanager.rs:15420-15427`); inbound HTLCs fail below tip plus 44
  (`:9381-9389`); inbound payments are accepted up to 2 hours past invoice
  expiry (`ln/inbound_payment.rs:271-279`).
- **Closes, monitors, broadcast tags, and `KVStore`.** Cooperative close takes
  fees from the funder's output (`build_closing_transaction`,
  `ln/channel.rs:8138-8160`); `closing_complete` (simple close) has no channel
  implementation. `closing_negotiation_ready()` (`ln/channel.rs:11685-11707`)
  requires no pending splice, inbound/outbound HTLCs, or fee update before
  cooperative closing begins. After the wallet answers the LSP's closing fee
  with `closing_signed` (`ln/channel.rs:12255-12263`), a disconnect before
  the LSP's final `closing_signed` clears closing state (`:10428-10434`),
  leaving the channel listed as `ResolvingHTLCs` (`:1693-1697, 11695-11699`)
  while the LSP can broadcast (traced in source, not reproduced).
  `ChannelMonitor` reports the holder's own confirmed commitment output as
  `ClaimableAwaitingConfirmations` (`HolderForceClosed`,
  `chain/channelmonitor.rs:3055-3064`) until
  `height + max(6, to_self_delay) - 1` (`:530-549`), then queues
  `SpendableOutputs` (`:6131-6137`). Monitors
  persist 1 block in 5 without a pending claim (`chain/chainmonitor.rs:572-581`)
  and `get_funding_txo` / `get_outputs_to_watch` take the monitor lock
  separately (`chain/channelmonitor.rs:2151, 2177-2180`).
  `BumpTransactionEventHandler::handle_htlc_resolution` tags anchor HTLC
  resolutions as `Claim` (`events/bump_transaction/mod.rs:793`), and
  `OnchainTxHandler::transaction_type` tags `HolderFundingOutput` as
  `UnilateralClose` (`chain/onchaintx.rs:493, 541, 934, 1152, 1259`);
  `Funding` is reused on 0-conf splice rebroadcasts
  (`chain/chaininterface.rs:37-42`). `KVStore::write` orders per-key writes
  with no compare-and-swap (`util/persist.rs:289-310`).
- **Output sweeper** (checked 2027-01-02 at `5e6e8039f`; `util/sweep.rs`,
  upstream PR #5181 on git.rust-bitcoin.org minus its last commit, plus fork
  `43cd6cb25`). The background processor runs
  the sweeper every 30 s (`lightning-background-processor/src/lib.rs:174,
  1294-1299`). Each run handles one output or batch at most once per block
  height at the `OutputSpendingFee` estimate (`>= 253 sat/kW`), persisting on
  intake. Fork `43cd6cb25` adds static non-TLV `SweepFeePolicy`
  (`max_feerate_sat_per_1000_weight: Option<u32>`, `max_fee_percent:
  Option<SweepFeePercent>` validated `1..=99` via `InvalidSweepFeePercent`),
  `SweepHoldReason::{FeeRateOverLimit, FeeShareOverLimit, Uneconomic}`,
  `OutputSweeper::{with_fee_policy, tracked_spendable_outputs_with_holds}`, and
  a unified pure `plan_sweep_step`: live `PendingFirstConfirmation` respends
  take precedence over deferred fresh or orphaned outputs and cap RBF bumps at
  `max_feerate_sat_per_1000_weight` (rebroadcasting unchanged once capped, keeping all
  inputs without per-input economic checks); fresh `PendingInitialBroadcast`
  outputs and isolated orphaned `previous_tx` groups run per-input marginal
  admission and batch `Self::sweep_weight` (including `VarInt(input_count)`)
  against `destination.minimal_non_dust()` and `max_fee_percent`, reporting a
  monotonic solo fee for held outputs and `Uneconomic` for dust-only or
  `>= 100%` fee failures. When `plan.selected_batch` is `None`,
  `regenerate_and_broadcast_spend_if_necessary` skips
  `get_change_destination_script()` and leaves `dirty = false` (no 30 s KV
  write spam) while still running `update_state` with `skip_persist = false` so
  `best_block`, confirmations and pruning persist. `track_spendable_outputs`
  registers each watched output with `Filter` (matching `ReadableArgs::read`),
  and `OutputSpendStatus::confirmed` handles confirmed external spends of
  `PendingInitialBroadcast` outputs without panicking. Pending replacements are
  recorded as latest before `broadcast_transactions`, which reports no refusal;
  once built, status never returns to `PendingInitialBroadcast`. Confirmed
  spends are tracked for `PRUNE_DELAY_BLOCKS = 4,038` blocks, whoever spent the
  output.

### LDK Node

Checked 2026-12-25 at pinned fork `a56fe9d` (paths under `src/`).

- **Open bump claims** (checked 2026-12-29 at `b108638`).
  `Node::has_open_bump_claims` (`lib.rs:1240-1246`) calls
  `wallet::close_bump::has_economic_open_bump_claims`
  (`wallet/close_bump/mod.rs:130-156`) on each channel monitor. It is true when
  any monitor has an unconfirmed `ChannelCloseAnchor`, or an unconfirmed
  `HolderHtlc` package (grouped by `claim_id` or outpoint, and by
  `has_preimage`) whose value ceiling (`htlc_value_ceiling_kwu`,
  `wallet/close_bump/mod.rs:77-126`) is at least `FEERATE_FLOOR_SATS_PER_KW`
  (253 sat/kWu).
- **Splicing, fee estimates, and events.** Fork exposes `Node::funding_fee_rate`
  (`lib.rs:2424`, 12-block `ChannelFunding` estimate, `fee_estimator.rs:102`;
  default max negotiated rate `1.5x` via `max_funding_feerate`, `:182-185`,
  overridable by `max_fee_rate`), `Node::max_splice_out_amount` (`lib.rs:2937`;
  returns `InsufficientFunds`, as does `splice_out_max`, when the balance
  cannot cover the fee and a non-dust output, `lib.rs:2916-2919`),
  `splice_in_with_inputs` (`lib.rs:2546`), and `bump_splice_out_fee`
  (`lib.rs:3130`), returning `SpliceContribution` / `SpliceBumpOutcome` and
  typed errors (`InsufficientFunds`, `InvalidOutpoint`,
  `SpliceContributionMismatch`, `InvalidFeeRate`, `FailStopped`). Fee
  estimates refresh at startup (`chain/mod.rs:349-375`) and every
  `DEFAULT_FEE_RATE_CACHE_UPDATE_INTERVAL_SECS = 600` s
  (`config.rs:32, 701, 718-728`; `chain/mod.rs:464-471, 494-496`), and are
  clamped to `500,000 sat/kW` (2,000 sat/vB, `fee_estimator.rs:17-22, 79-85`;
  `OutputSpendingFee` uses 12 blocks at `:111`). `bitcoind` exposes
  `get_mempool_minimum_fee_rate` (`chain/bitcoind.rs:1024`), Esplora does not.
  The on-chain wallet is BIP 84 P2WPKH (`builder.rs:2034-2056`).
  `build_splice_in_with_all_contribution` (`lib.rs:2380-2420`) spends
  confirmed, unlocked coins (`list_confirmed_funding_inputs`,
  `wallet/mod.rs:3077-3130`) with no change output, requiring value added
  `>= DUST_LIMIT_SATS` (`546`, `wallet/mod.rs:160`), with zero anchor reserve
  for `trusted_peers_no_reserve` (`lib.rs:4201-4218`).
  `splice_in_with_inputs` resolves exact outpoints (`wallet/mod.rs:3135`),
  checks `ExpectedSpliceInContribution` (`types.rs:725`, `lib.rs:2270-2354`)
  before locking inputs atomically (`wallet/mod.rs:2652`), failing with
  `SpliceContributionMismatch` or `InvalidOutpoint` (`error.rs:163-165`).
  `Event::SpliceNegotiated` (`event.rs:501-517`),
  `Event::SpliceNegotiationFailed` (`event.rs:531-554`), and
  `Event::SpliceDiscarded` (`event.rs:598`, variant 249, `SpliceDiscardReason`
  at `:748`; `Abandoned` skipped for `FundingInfo::Contribution` at `:1722,
  3712`; `user_splice_id` at fork TLV `1_000_001` in
  `wallet/payment_tracker.rs:48`) expose `user_splice_id`; round fee/rate live
  only in `ChannelDetails::splice_details` (`types.rs:496, 689-779`).
  `replay_until_saved` (`event.rs:1298`) replays `SpliceNegotiationFailed` once
  so LDK offers it again only after writing the `ChannelManager` that contains
  it (keeping `splice_request_pending` true and holding later events behind it;
  `ChannelClosed` and `SpliceDiscarded` are not themselves replayed this way); a saved
  failure still does not prove the round cannot confirm, since LDK also reports
  a round as failed whose signatures may have left.
  `Node::splice_request_pending` (`lib.rs:2576`, callable before `Node::start`)
  queries `ChannelManager` across every monitor's channel (including closed
  channels until archived, `>= 4,032` blocks after settlement).
  `ChannelManager::list_channels` returns open channels only (rust-lightning
  `ln/channelmanager.rs:4369-4371`, wrapped by `Node::list_channels` at
  `lib.rs:1516-1522`).
- **Send and splice-out estimates** (checked 2026-12-29 at `333f05c`).
  `Node::estimate_splice_out` (`lib.rs:2958`) builds the max splice-out from one
  `ChannelDetails` snapshot and returns its amount and fee.
  `OnchainPayment::{estimate_send_fee, estimate_send_all}`
  (`payment/onchain.rs:502, 530`; `wallet/mod.rs:3061, 3076`) each build a
  temporary PSBT under one wallet lock, draining to a peeked change script so
  that no address is revealed. `estimate_send_fee` with `retain_reserves`
  refuses as `send_to_address` does when the spendable balance cannot cover the
  amount, fee and anchor reserve. `bdk_wallet` 3.2.0 selects coins by branch and
  bound, falling back to `SingleRandomDraw`
  (`src/wallet/coin_selection.rs:121, 404`), so a later build of the same send
  can select other coins and pay another fee.
- **External splice-out tracking and channel-only splice bumps.** Upstream
  `interactive_funding_figures` (`wallet/mod.rs:4626-4642`; ldk-node#930)
  skips external splice-outs moving zero wallet funds, and incremental BDK sync
  watches only revealed scripts (`wallet/mod.rs:821-823`). Fork adds
  `Node::splice_out_rounds(user_splice_ids)` (`lib.rs:3278-3310`, callable
  before `Node::start`; `SpliceOutRound` at `splice_watch.rs:72`) watching
  every round from before signing (`watch_splice_out`, `event.rs:1196-1223,
  4118`; non-wallet outputs via `round_to_follow`, `splice_watch.rs:414`;
  unfollowed funding mismatch cancelled before signing at
  `event.rs:4138-4152`). The read order is the watch, then `ChannelManager`,
  then the monitors (`splice_watch.rs:142-158`). State priority (`:114-132`)
  assigns `Signed` to a confirmed round, `Dead` if another spend of the
  funding is `ANTI_REORG_DELAY` deep, `Signed` if a monitor watches the round,
  `Undecided` if the channel still tracks it, `Dead` if a monitor on the
  funding does not watch it, and `Undecided` otherwise. Rounds return in record
  order with `ANTI_REORG_DELAY`-settled watches after live ones and never
  updated again (`:368, 466, 475`); `SpliceTxStatusChanged` re-emits when a
  competing spend reaches `ANTI_REORG_DELAY` (`:269-289, 640-700`). Documented
  safety precondition (`lib.rs:3278-3310`): `Dead`, or no round, may rest on a
  close or abort that LDK has not persisted and a crash can bring the round
  back; another splice-out is safe, while paying another way is safe only once
  LDK has persisted the failure (`SpliceNegotiationFailed`) or a competing spend
  of the round's funding is `ANTI_REORG_DELAY` deep (`lib.rs:3299-3301`). A txid belongs to the last
  request it was signed for (`lib.rs:3285-3287`), serialised under
  `owned_locks.rs:197-205`; ids sit at odd TLV `1_000_001`
  (`splice_watch.rs:190`), which an older version drops on rewrite.
  `Node::bump_splice_out_fee` (`lib.rs:3130-3263`, `SpliceBumpOutcome` at
  `payment/onchain.rs:89-101`) checks fail-stop, running state, `u32` sat/kWu
  bounds, active candidates, no confirmed candidate, pure splice-out prior
  contribution, and `expected_prior_ids`, then builds a channel-only
  contribution (`FundingTemplate::with_prior_contribution(feerate, feerate)`
  with no coin selection source) and submits via `contribute_splice_typed`.
- **On-chain wallet sync, UTXOs, and direct prepare-persist-broadcast.**
  Upstream BDK sync updated the payment store without events (ldk-node#448
  draft waits for `ANTI_REORG_DELAY`). With
  `Config::emit_onchain_wallet_synced_events` (`config.rs:467`),
  `Wallet::apply_update` (`wallet/mod.rs:850-896`) updates the wallet and
  payment store (`:1070`) before `report_sync` (`:390-398, 879`) emits
  `Event::OnchainWalletSynced` (`event.rs:568`, variant 253) with
  `txs: Vec<OnchainSyncedTx>` (TLV 5, `:709, 728`).
  `BroadcastPackage::channel_tx_facts` (`tx_broadcaster.rs:36`) and
  `Wallet::record_broadcast_facts` (`wallet/mod.rs:460`, called at
  `chain/mod.rs:659` before broadcast) record LDK broadcast roles so external
  claims classify as `TransactionType::Claim` on first sync. Fork adds
  `OnchainPayment::{list_unspent, tx_status, max_send_amount}`
  (`payment/onchain.rs:106-124, 194, 205, 418`; `wallet/mod.rs:2926, 2989-3015`,
  with `UnspentOutput::is_internal` distinguishing BDK internal change/sweeps
  from external addresses, `builder.rs:2040, 2056`, `wallet/mod.rs:6363, 6556`,
  and `tx_status` covering spent txs and ancestor conflicts) and trailing
  `min_confirmations: Option<u32>` forwarded to
  `TxBuilder::exclude_below_confirmations` (`wallet/mod.rs:2828, 3268, 4028`).
  Because upstream `send_to_address`, `send_all_to_address`, and
  `bump_fee_rbf` (`payment/onchain.rs:344, 381, 455`; `wallet/mod.rs:4193-4246,
  5948-5982`) broadcast before returning `Txid`, fork adds
  `OnchainPayment::{prepare_send_to_address, prepare_send_all_to_address,
  prepare_bump_fee_rbf, prepared_onchain_tx, broadcast_prepared_onchain_tx,
  best_block_height}` (`payment/onchain.rs:52-82, 210-329`;
  `wallet/prepared_tx.rs`, namespace `prepared_onchain_txs`, `io/mod.rs:47`,
  TLVs `1_000_002+`, tags `253+`, `BumpRbf` tag `255`). These methods sign and
  persist `PreparedOnchainTxRecord` under
  `FailStopOperation::PreparedOnchainTxWrite` before applying the transaction
  to BDK and writing `onchain_tx_records/` and `pending_payments/` under
  `PreparedOnchainTxPersist`, without broadcasting. Persisting the prepared
  record and payment entries commits the send: a later chain-tip update can
  rebroadcast it, and it cannot be cancelled. Repeating a call with the same
  `(op_id, params)` is idempotent (`Option<FeeRate>` compared); mismatches fail
  with `PreparedOnchainTxMismatch`, rates below 25 sat/kWu (`6d3123f`, checked
  2026-12-31) with `InvalidFeeRate`, undecodable records with
  `CorruptPreparedOnchainTx`.
  `prepared_onchain_tx` is callable before `Node::start` and after a fail-stop,
  while `broadcast_prepared_onchain_tx` (`PreparedBroadcastOutcome::{Broadcast,
  Skipped}`) is callable before `Node::start` for startup recovery and refused
  after a fail-stop; `ensure_prepared_tx_applied` (`wallet/mod.rs:3378-3614`)
  restores missing/evicted sends, checks conflicts and missing parents,
  preserves original `PaymentId` on `BumpRbf`, and extends `conflicting_txids`.
  At `333f05c` (checked 2026-12-29), `ensure_prepared_tx_applied`
  (`wallet/mod.rs:3645`) does not broadcast a transaction with a locked input,
  `ChainTipChanged` (`wallet/mod.rs:1357-1382`) holds back locked-input
  non-channel sends (`tx_type: None`, including after same-tip classification)
  until unlock, `apply_mempool_txs` (`wallet/mod.rs:1140-1192`) drains
  unfinished syncs before eviction protection, and `apply_mempool_update`
  (`chain/bitcoind.rs:579-590`) marks fetched mempool transactions emitted only
  after `apply_mempool_txs` returns; `prepare_send_to_address` and
  `prepare_bump_fee_rbf` (`:3928, 4118`) refuse
  with `ChannelCloseUnresolved` when `ChannelLiveness::has_unresolved_close`
  (`wallet/provenance.rs:565`, no open channel and a monitor with a claimable
  balance) holds; and `prepare_bump_fee_rbf` takes the recipient's address and
  amount, which the replaced transaction must already pay.
  `prepare_bump_fee_rbf` enforces ownership,
  channel safety, no confirmed replaced tx, no in-view descendant or locked
  output, conflict with target, a 25 sat/kWu floor, `u32` bounds,
  `old_fee_rate + FeeRate::BROADCAST_MIN`, anchor reserve, and BIP 125 Rules 3
  and 4 on signed weight. `DataStore::mutate_with` (`data_store.rs:495-512`)
  serialises RMW transitions.
- **Fee rates of sends** (checked 2026-12-31 at `a533ce2`).
  `Node::onchain_fee_estimates` (`src/lib.rs:2502-2509`) returns the
  `OnchainPaymentLow`, `OnchainPayment` and `OnchainPaymentHigh` targets (144,
  6 and 1 blocks, `src/fee_estimator.rs:108-112`), each raised to at least the
  one below it. Those three are clamped from below at
  `MIN_ONCHAIN_FEERATE_SAT_PER_KWU = 25`, while `ChannelFunding` and LDK's
  targets stay at 253 (`src/fee_estimator.rs:85-97`). `bump_splice_out_fee`
  refuses a rate under LDK's RBF minimum plus 2 sat/kWu as `FeeRateTooLow`
  (`src/fee_tiers.rs`, `MIN_SPLICE_RBF_EXTRA_SAT_PER_KWU`).
- **Broadcast-round application and `input_owners` locks.**
  `ChainSource::continuously_process_broadcast_queue` (`chain/mod.rs:642-678`)
  hands accepted broadcasts to `Wallet::queue_broadcast_rounds` /
  `apply_broadcast_rounds` (`wallet/mod.rs:490, 532, 593`), applying the
  latest own funding round as unconfirmed so inputs leave `list_unspent`
  without waiting for sync. The task waits on the wallet persister
  (`wallet/mod.rs:853`), and `ChannelReady` does not wait for it
  (`event.rs:3399-3465`); promotion keeps the tracker entry so the round still
  applies if the lock wins. Until sync reports the round,
  `unreported_round_outputs` (`wallet/mod.rs:2361, 2821, 3220, 4011`; rebuilt
  at start via `unreported_rounds_at_start`, `:311`, `builder.rs:2256`) keeps
  its unconfirmed outputs unspendable. `input_owners`
  (`wallet/input_owners.rs:68`) tracks lock owners (splice reservation, signed
  round, channel open, `Unattributed`); owned coins skip sync's confirmed-spend
  unlock (`wallet/mod.rs:994`) and retire (`input_owners.rs:489`) only after a
  6-block-deep spend or once LDK and monitor prove the round dead
  (`Unattributed` retires on spend only). `sweep_locks_at_start`
  (`wallet/owned_locks.rs:668`) re-locks owned coins and adopts negotiated
  candidates (`adopt_candidates`, `input_owners.rs:431`); `record_signed_round`
  records every coin `sign_owned_inputs` signed (`wallet/mod.rs:4496`,
  `event.rs:4045`). `InputOwners::sign` (`input_owners.rs:289`) refuses
  cross-owner reuse (`SignRefusal::RecordedOtherwise`, `:173`); an
  `Unattributed` coin is signed only for a round sharing its previous funding
  with a recorded round that spends it. `sample_monitor`
  (`input_owners.rs:805`) brackets `get_outputs_to_watch` with two
  `get_funding_txo` reads. Owner, lock, flush, and marker writes arm
  `FailStopGuard` (`owned_locks.rs:206-306`, `fail_stop.rs:325-332`), and
  cancellable tasks aborted during `Node::stop` (`lib.rs:3956`,
  `runtime.rs:141-149, 207-232`, `config.rs:206-209`: 5 s retirement abort,
  30 s event-handler abort; broadcast loop `lib.rs:810-812`, LSPS2 loop
  `lib.rs:1009-1027`, `liquidity/service/lsps2.rs:1602-1625`) trip fail-stop
  (`Cancelled`), refusing `Node::start` (`lib.rs:335-338`) and all splices or
  bumps (`begin_hand_over`, `owned_locks.rs:206`, and again after the write
  before signing). LDK can still take a contribution if the fail-stop lands
  just after the check; the node then signs nothing more in that session, while
  a splice already awaiting signatures resumes in the next build.
  `InputOwnersStore::read` (`input_owners.rs:914-940`, `builder.rs:2265-2269`)
  fails build with `ReadFailed` on I/O errors; corrupt records or a record
  missing beside `input_owners_written` rebuild as `Unattributed`
  (`resolve_read`, `:885`; `Node::input_owners_report`, `lib.rs:1124`,
  `InputOwners::held`, `input_owners.rs:189`); both record and marker missing
  falls back to `plan_sweep` (`:675`), which can unlock an unconfirmed promoted
  splice's coin (inference). Force-close and HTLC bump coin selection excludes
  `Open`, `Unattributed`, promoted `Round`, and other-channel `Round` locks via
  `InputOwners::signed_or_unattributed_locked_outpoints` (`input_owners.rs:185-199`,
  `wallet/close_bump/mod.rs:570-572, 900`; spec 00, External evidence).
- **Monitors, sweeper, and Lightning payment retries.**
  `ChainMonitor::new_async_beta` runs deferred (`builder.rs:2356`).
  `SpendableOutputs` forwards outputs to the sweeper except those already
  paying the on-chain wallet (`event.rs:2984-3002`); `list_balances` reads
  monitors then sweeper (`lib.rs:3576-3621`), creating a brief overlap window.
  `crates/ldk-engine` wires static `SweepConfig` via
  `NodeBuilder::set_sweep_config` directly to
  `OutputSweeper::with_fee_policy` without altering
  `OnchainFeeEstimator::get_est_sat_per_1000_weight(OutputSpendingFee)`, and
  populates `PendingSweepBalance::PendingBroadcast { hold, .. }` from
  `OutputSweeper::tracked_spendable_outputs_with_holds`. `sync_wallets`
  triggers a sweep pass on completion (`lib.rs:3386`); pending sweeps expose
  `PendingBroadcast` and `latest_spending_txid`. Outbound Lightning sends are
  recorded pending before handing to LDK (`payment/bolt11.rs:176`) and retried
  for 10 s (`config.rs:41, 453-455`). Bought LSPS2 invoices request and register
  a final CLTV delta of 44 (`liquidity/client/lsps2/mod.rs:54, 1280, 1294,
  1319`).

### LDK Server and LSP LDK Node

Checked 2026-12-25 at pinned LSP LDK Server `3c4a656` (pinning LDK Node
`8902f23` and rust-lightning `8653ce2e1`).

- **LSPS2 buy blocking and expiry.** The LSP's LDK Node does not serve an
  LSPS2 buy while a client splice is pending; it leaves the buy queued
  (`src/liquidity/service/lsps2.rs:1432-1480`), serves it on `ChannelReady`
  (`src/event.rs:2754-2766`), and fails it after `valid_until` (48 h,
  `LSPS2_GETINFO_REQUEST_EXPIRY`, `src/liquidity/service/lsps2.rs:48`). The
  LSP fails held HTLCs back at `cltv_expiry - 39` (`HTLC_FAIL_BACK_BUFFER`,
  `lightning/src/ln/channelmanager.rs:17484`,
  `lightning/src/chain/channelmonitor.rs:326, 339, 372`). Inference: combined
  with the wallet's 44-block final CLTV delta on bought invoices (LDK Node,
  above) and 44-block inbound minimum (rust-lightning, above), a splice needs
  at least one block to lock, so a payment with no extra CLTV margin cannot
  outlast it.
- **Client-opened channels.** `OpenChannelRequest` (`src/event.rs:2309-2445`)
  accepts zero-conf only via `TrustedChannelFeatures::ZeroConf` (`:2409-2417`).
  `apply_channel_splice_settings` (`src/liquidity/service/lsps2.rs:228-250`)
  applies only to LSPS2 client channels, and LDK Server reserves
  `anchor_per_channel_reserve_sats` per anchor channel
  (`ldk-server/src/util/config.rs:84`).

### BDK

- **Replacement increment** (checked 2026-12-31, `bdk_wallet` 3.2.0):
  `build_fee_bump` requires the old rate plus `FeeRate::BROADCAST_MIN`, 250
  sat/kWu (`src/wallet/mod.rs:1449-1456`), and sets
  `incremental_relay_feerate` to the same (`:3668`).
Checked 2026-12-25 at `bdk_wallet` 3.2.0 / `bdk` `1028b3f`.

- `bdk_esplora` evicts every expected txid absent from a script's history
  (`crates/esplora/src/async_ext.rs:448-480`), so a lagging Esplora replica
  evicts a newly broadcast splice and re-lists its locked inputs.
- `TxGraph` treats an unconfirmed transaction as mempool-seen only while
  `last_seen > last_evicted` (`crates/chain/src/tx_graph.rs:1215-1228`).
  Sync timestamps both from its start in whole seconds
  (`crates/core/src/spk_client.rs:296`), so a sync in the same second as an
  eviction leaves the transaction evicted.

### BOLTs and BIPs

Checked 2026-12-23 to 2026-12-25 at `bolts` master `191462825` (via bkb),
BIP 125, and BIP 431.

- **BOLT 2 (`tx_init_rbf`) and BOLT 9 (`option_zeroconf`).** BOLT 2: "MUST NOT
  send `tx_init_rbf` if it has previously sent `splice_locked`", "MUST NOT
  send `tx_init_rbf` if `option_zeroconf` has been negotiated", and for the
  receiver: "If `option_zeroconf` has been negotiated: MUST send a `warning`
  and close the connection or send an `error` and fail the channel", because
  splice RBFs double-spend each other. BOLT 9 lists `option_zeroconf` (bits
  50/51) as "Understands zeroconf channel types" in `INT`. Inference: Tender's
  per-splice RBF rule preserves the safety rationale (no RBF after
  `splice_locked`), though on an init-bit reading of "negotiated" it departs
  from the text (Open questions).
- **BOLT 2 (quiescence, `next_funding`, `tx_abort`, `commitment_signed`).**
  Quiescence rationale: if both sides send `stfu` simultaneously, "the
  'initiator' is arbitrarily considered to be the channel funder (the sender
  of `open_channel`)". On `channel_reestablish` `next_funding`: matching the
  latest interactive funding requires retransmitting `commitment_signed` /
  `tx_signatures`; a different `next_funding` requires failing the channel;
  otherwise `MUST send tx_abort`. On `tx_abort`: sender and receiver
  "`SHOULD` forget the current negotiation" if `tx_signatures` has not been
  sent (`SHOULD`, not `MUST`). Once peers exchange commitment signatures, they
  must remember splice details to resume across disconnects. Inference: an LSP
  that missed or lost an abort follows BOLT 2 when completing the round.
- **BOLT 3 (simple close).** Under `closing_complete`, "the node sending
  `closing_complete` ('the closer') pays the fees".
- **BIP 125 (RBF).** Rule 3: replacement pays at least the sum of absolute
  fees of all original transactions. Rule 4: replacement also pays for its own
  bandwidth at or above the node's minimum relay fee rate.
- **BIP 431 (TRUC).** Rule 2: "Any TRUC transaction's unconfirmed ancestors
  must all be TRUC."

### Bitcoin Core and electrs

- **Relay fee defaults** (checked 2026-12-31, `bitcoind` 32.1
  `--help-debug`): `-minrelaytxfee` and `-incrementalrelayfee` both default to
  0.000001 BTC/kvB, 100 sat/kvB.
- **Bitcoin Core `v32.2` (`361336edc`), checked 2026-12-23.**
  `doc/policy/mempool-replacements.md` includes in-mempool descendants among
  the replaced originals for BIP 125 Rule 3 and uses `-incrementalrelayfee`
  for Rule 4. Transactions below the current mempool minimum are rejected with
  "mempool min fee not met" (`src/validation.cpp:704-707`).
- **Blockstream `electrs` (`a5e1bd6ed`), checked 2026-12-14.** Serves
  `/fee-estimates` (`src/rest.rs:1764`) and exposes no route for the node's
  mempool minimum fee rate.

### lightning-kmp

Checked 2026-12-04 at `091a0fa` (under
`modules/core/src/commonMain/kotlin/fr/acinq/lightning/`).

- `SwapInManager.kt:38-51`, `io/Peer.kt:1463-1481`,
  `payment/LiquidityPolicy.kt:29-44`, `NodeParams.kt:272-276`: splices in
  deeply confirmed non-dust coins at the funding fee rate, refusing if the fee
  exceeds `maxRelativeFeeBasisPoints` (default 30%) or `maxAbsoluteFee`
  (default 2,000 sat), freeing inputs on refusal.

### mempool.space

Checked 2026-12-04 via `/api/v1/mining/blocks/fee-rates/1y` (8-hour windows)
and `/3y` (12-hour windows), reporting `avgFee_50` (average of block median
fee rates).

- In the year to 2026-12-04, `avgFee_50` never exceeded 7 sat/vB (99th
  percentile 4 sat/vB). Over the three years from 2023-12-04, its median was
  3 sat/vB, 90th percentile 29 sat/vB, 95th percentile 57 sat/vB, above
  25 sat/vB in 11.5% of windows and above 50 sat/vB in 6.1%.

## Open questions

- **Telling LDK's sweeper that a broadcast was refused.** A refused
  replacement stays the sweep's recorded spend, and the one LDK rebroadcasts,
  until a sweep confirms or a later bump replaces it (Failure modes). The
  wallet does not show that txid, so only LDK Node's own report is wrong.
  Settled by a broadcaster in rust-lightning that reports what the backend
  accepted.
- **Zero-conf splice-out.** The LSP could lock a pure splice-out at zero
  confirmations, saving the wait after every send, if it did so only when the
  splice's fee rate is at least its own estimate. That is an LSP patch that
  decides depth by contribution kind and rate. Settled if the one-block wait
  proves slow in use.
- **On-chain receive at zero confirmations.** A deposit waits one
  confirmation, then the LSP's depth. Phoenix avoids this with
  swap-in-potentiam addresses that the user cannot spend alone before a
  timeout, so the LSP can lock at once. Settled by a spec for those addresses,
  and by LDK splicing a two-party input.
- **The LSP's depth by amount.** At one block, the LSP's exposure is a
  one-block reorg plus a double-spend of the deposit, bounded by the deposit.
  A depth that grows with the amount would bound it further. Settled by the
  LSP's operator.
- **Bumping a stuck splice-in.** A splice-in bids the estimate and cannot be
  bumped from any surface. Whether the wallet bumps it itself, up to the
  limit, when a receive needs inbound or a send is refused. Settled once a
  stuck splice-in is seen in use.
- **A send merged into the wallet's pending splice.** An RBF may carry a new
  contribution (BOLT 2), so a send could join an unlocked splice-in instead of
  being refused. Settled with the bumping question.
- **One splice for a send and the coins waiting.** A send could also spend
  coins held over the limit in the same splice. Settled by whether held coins
  prove common.
- **The mempool's own floor.** A rate, down to 0.1 sat/vB, may sit under the
  chain source's current mempool minimum and never relay. LDK Node reads that
  minimum only from bitcoind, and Blockstream's electrs does not serve a route
  for it (External evidence). Settled by an endpoint for it upstream.
- **RBF on a zero-conf channel, upstream.** The per-splice rule reads BOLT 2's
  "`option_zeroconf` has been negotiated" as the channel type (External
  evidence), and bumping relies on that reading until the BOLTs answer,
  because waiting would leave a stuck splice-in unbumpable. On the other
  reading, a peer may answer the wallet's `tx_init_rbf` by failing the
  channel, where upstream LDK answers with `tx_abort` (External evidence).
  Both ends run the patch (Boundaries & constraints), so the wallet has no
  such peer. Settled by asking on the BOLTs whether a splice with a nonzero
  depth may be RBFed on such a channel. If not, the patch is withdrawn and the
  fallback in "Zero confirmations and fee bumping" applies.
- **A wallet-opened channel.** Opening from the wallet would splice nothing
  and spend the deposit at once. It needs the LSP to treat such a channel as
  an LSPS2 client channel, with zero reserve and no anchor reserve. Settled if
  waiting for the first Lightning receive proves a wart.
