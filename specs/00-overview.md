# Spec 00: Overview

## Motivation

A self-custodial Lightning wallet that is as easy to use as Phoenix, built on
LDK, against an LSP its maintainer runs on LDK Server. The keys, the channel
state and every payment decision stay on the user's device. The LSP sells
inbound liquidity and relays payments, and nothing else.

Phoenix sets the bar: one channel to the LSP, a single balance covering
on-chain and Lightning funds, and a receive that works on first launch
without the user knowing what a channel is. Every mechanism below exists to
match that on LDK, using LDK's released protocols where they are enough and
the smallest extension where they are not.

The wallet has four parts, each specified in its own spec as it is built:

- **Liquidity**: how the wallet gets inbound capacity from the LSP and what it
  pays for it.
- **Balance**: splicing on-chain funds in and on-chain sends out, so the user
  sees one number.
- **Payments**: sending and receiving over the one channel, with routes from
  Rapid Gossip Sync.
- **Surfaces**: a desktop daemon with a CLI as its client first (spec 01);
  a mobile surface later, embedding the same library.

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
wallet and this LSP speak would have no other implementation to test
against and no spec to hold the LSP to, and it would be tempting to drop the
fee quote along the way. The splice branch below adds no message: it is the
splice option proposed for bLIP-52 itself (Evidence).

**Rejected: channels whose commitment pays a fee.** On non-anchor and anchor
channels the LSP proposes a commitment feerate and the wallet closes the
channel when it judges that feerate too low. A wallet and an LSP reading
different fee sources can disagree in a fee spike, and the user loses the
channel for it (Evidence). Non-anchor channels would let the wallet close
alone with no coins of its own, but only at the feerate last agreed, and
LDK does not support the legacy anchors Phoenix started on. Zero-fee
commitments remove the feerate from the channel; LDK documents them as
needing an on-chain reserve, and the wallet relies on the LSP instead.

**Rejected: LSPS2 exactly as written, a new channel for each shortfall.**
Every new channel splits the balance, costs an on-chain open, and leaves
payments larger than any one channel to multi-part routing. The user would
see channels.

## Behavior

### One channel

- The wallet has at most one usable channel, and it is with the LSP. The
  wallet never opens a channel to anyone else, and accepts channels from the
  LSP only.
- The LSP adds capacity to that channel by splicing. It opens a new channel
  only when the wallet has none.

### Liquidity: LSPS2 on the wire, a splice when a channel exists

- When a receive needs more inbound capacity than the channel has, the wallet
  buys it through LSPS2 (bLIP-52): it fetches the LSP's
  `opening_fee_params`, refuses any that exceed the user's limits, and buys
  with the one it accepts. The invoice routes through the
  `jit_channel_scid` the LSP returns.
- When the payment arrives at the LSP:
  - If the wallet has no channel, the LSP opens one at zero confirmations, as
    bLIP-52 specifies.
  - If the wallet has a channel, the LSP splices its own funds into it, at
    least the amount of the payment, locks the splice at zero
    confirmations, and then forwards the payment. This is the splice option of the bLIP-52
    revision in lightning/blips#65.

  The wallet cannot tell the two apart on the wire until the channel or the
  splice arrives, and it checks both the same way. If the wallet disconnects
  or the splice fails before `tx_signatures` are exchanged, the LSP fails the
  payment back with `temporary_channel_failure`.
- Either way the LSP forwards the payment minus the quoted fee. The wallet
  claims it only if the fee withheld is at most the `opening_fee` it bought
  (bLIP-52 §5). Otherwise it fails the payment back to the payer.
- When the channel already has enough inbound capacity, the invoice routes
  over the channel itself and the LSP takes only its routing fee.
- The LSP adds more inbound capacity than the payment needs, by its own
  policy, so that most receives find the channel already large enough and
  need no splice. Every splice costs an on-chain transaction; without the
  margin, each receive that outgrows the channel would pay for one.

### Zero confirmations, and whose trust it is

- The wallet accepts the LSP's channel at zero confirmations and locks every
  splice on it at zero confirmations. It extends this trust to the LSP only.
  On a splice the trust covers the whole channel balance, not only the
  amount the splice adds (Failure Modes).
- The LSP locks a splice at zero confirmations only when the wallet
  contributed no inputs or outputs to it. A splice that spends the wallet's
  on-chain coins waits for the LSP's configured depth, because the wallet
  could still double-spend those coins. In LDK 0.3 this is configuration:
  the LSP sets `outbound_splice_min_depth` to 0 and `inbound_splice_min_depth`
  to its depth, and the wallet sets both to 0.
- Whoever funds a splice reserves the coins it selected from the moment it
  selects them until the splice confirms or is abandoned. No other open,
  splice or on-chain send may spend a reserved coin, and the reservation
  survives a restart. A coin spent twice by accident does the same damage as
  one spent twice on purpose (Failure Modes).

### Channel type: zero-fee commitments

- The channel uses zero-fee commitments: the commitment transaction pays no
  fee and carries a keyless pay-to-anchor output, so whoever has coins can
  get it confirmed by spending that output in a child transaction. Neither
  side ever proposes a commitment feerate, so the two cannot disagree on one.
- The wallet keeps no on-chain coins of its own and holds no fee reserve. It
  relies on the LSP, or anyone else holding coins, to get a force-close
  confirmed. This is the same trust Phoenix users place in their LSP.

### One balance

- The balance the user sees is what the wallet can spend: its side of the
  channel, less any payment on its way out. The LSP holds no channel reserve
  against the wallet, so the user can send the whole balance; a reserve would
  show only as funds the user owns but cannot spend, for a reason no user
  needs to know. On-chain funds the wallet receives are spliced into the channel,
  and on-chain sends are spliced out of it. The wallet does not show the user
  a separate on-chain balance.
- An amount that is on its way but not yet spendable (a splice-in waiting for
  the LSP's depth, an incoming payment not yet claimed) is shown as pending
  beside the balance, never added to it.

### Fees the user sets

- Every fee the wallet can be charged has a limit the user sets: the LSP's
  liquidity fee (a maximum proportional rate and a maximum total), the
  routing fee on a send, and the on-chain fee rate of a splice. A fee over its
  limit is refused, never paid silently. The refusal names the limit, and the
  quote wherever the wallet sees one.
- The liquidity fee is checked against the amount received, so a receive
  that may need inbound capacity has an amount; the wallet issues no
  amountless LSPS2 invoice, since LDK Node's amountless path cannot enforce
  the maximum total before the invoice exists (Evidence). The maximum
  proportional rate is in parts per million, as bLIP-52's `proportional` is.
  The wallet accepts a quote only if its `opening_fee` for the amount
  (bLIP-52, "Computing The `opening_fee`") is at most the maximum total, and
  at most the rate limit applied to the amount and rounded up as bLIP-52
  rounds. A quote within the rate limit is still refused when its
  `min_fee_msat` is over that rounded-up amount.

### Routing

- The wallet takes its view of the network from a Rapid Gossip Sync snapshot
  and computes routes itself, so a cold start can pay once the snapshot is
  applied.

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

A notification only wakes the wallet. It carries no amount, and the wallet
acts only on what it then learns over its connection to the LSP. The desktop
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
  inputs or outputs;
- reserve the coins behind every open and splice it funds until that
  transaction confirms, across all its clients;
- negotiate zero-fee commitments, and get a force-close of the wallet's
  channel confirmed when asked;
- open its channel with no reserve held against the wallet, carrying the risk
  that a client broadcasts an old state with nothing of its own to lose;
- be reachable whenever the wallet sends or receives, since every payment
  crosses its channel.

The LSP runs LDK Server on a patched LDK stack where upstream lacks what this
spec needs: LDK Node main does not yet reserve the coins behind an open or
a splice, and LDK Node's LSPS2 service, which LDK Server runs, has no splice
branch (Evidence). Both are in
progress upstream. Until they land, the patches are the LSP's, and each is
offered upstream.

The LSP's operator runs the chain source the wallets sync from, and the
LSP's node uses it too. Package broadcast of a zero-fee commitment and its
child goes through the LSP's node. The chain source sees every script the
wallets watch; it is trusted for privacy as the LSP is for liquidity. The
wallet also depends on an RGS server. A mobile surface adds a notification
delivery service: the server its webhook points at, which checks the LSP's
signature on each notification and passes it to the mobile OS's push
service.

## Failure Modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| LSP offline, no payments pending | Cannot send or receive; the balance is still shown | The wallet's. It can broadcast its commitment, but with no coins of its own it needs someone to pay for the child transaction before the commitment confirms. Nothing is at risk while it waits |
| LSP goes silent after the wallet revealed the preimage of a payment it received | The payment shows as received but the channel stops updating | At risk: the LSP can wait for the payment's expiry and claim it on chain, and the wallet cannot confirm its own commitment and claim first without coins for the child transaction (Open Questions) |
| LSP quotes over the user's limit | The receive is refused before an invoice exists, with the limit only; the quote is not known to the wallet (Open Questions) | Nothing moved |
| The amount is outside every quote's payment-size range | The receive is refused before an invoice exists, as a failed liquidity request; the range is not known to the wallet (Open Questions) | Nothing moved |
| No route to the payee within the user's routing-fee limit | The send is refused with the limit; LDK Node does not say that no route fit (Evidence) | Nothing moved |
| The channel to the LSP is not reestablished after the node starts (a daemon start, a mobile wake) | A send or receive waits briefly for it, then is refused; a receive never buys a second channel for it | Nothing moved |
| LSP withholds more than it quoted | The payment is failed back, and the wallet raises an event naming the fee withheld and the fee quoted; the invoice stays open for a retry (spec 01) | The payer keeps it; the LSP's splice or channel, if made, holds only the LSP's funds |
| The wallet disconnects or rejects the open before it is signed, or the splice fails before `tx_signatures` | The LSP fails the payment back at once with `temporary_channel_failure` (bLIP-52 §5 for an open, lightning/blips#65 for a splice), so the payer can retry | The payer keeps it |
| A splice or open fails after it is signed | The incoming payment is not claimed and fails back at its expiry | The payer keeps it |
| LSP double-spends a zero-confirmation open | The new channel and the payment received through it disappear | The LSP. This is the trust the wallet places in it, and the reason it is placed in the LSP only |
| LSP double-spends its input to a zero-confirmation splice, on purpose or because it reused a coin it had not reserved | The splice never confirms. The old funding output is still unspent, but the wallet's commitments on it were revoked by the updates made after the splice locked, so the channel can only be closed by the LSP or on a revoked state | The LSP can take the whole channel balance, not only what the splice added (inference from how splicing reuses commitment numbers; not traced in LDK's code) |
| The wallet broadcasts a revoked state | Nothing; only a buggy or malicious wallet does this | The LSP claims the state's outputs with the revocation key. With no reserve the wallet's side of that state may be empty, so the wallet risks nothing by trying: this is the risk the LSP accepts for its clients |
| RGS snapshot unavailable | Sends route on the last snapshot applied, or fail with a named error on a cold start | Unaffected |
| Wallet state lost, seed kept | See Open Questions | See Open Questions |

## Constraints

- Lightning from LDK Node, pinned to a revision of its main branch on both the
  wallet and the LSP, on LDK 0.3: zero-fee commitments, splice records and
  the per-contribution splice depths are in no release of LDK Node. The
  per-contribution depths need LDK 0.3-rc4 or later; until both ends pin
  such a revision, the splice depth rule under "Zero confirmations" cannot
  hold (Open Questions). Both run
  the same revision, and LDK Server is built against it: splicing moved
  feature bits between LDK 0.2 and 0.3 (Optech Newsletter #392), and two
  ends on different revisions can fail to splice. Where the wallet needs
  LDK Node to do more, it pins that revision plus its own patches, carried
  in a fork and offered upstream, which change what LDK Node tells the
  wallet and nothing it says to a peer. Every pre-release dependency is
  pinned to the commit its Evidence was read at.
- Fee limits are parameters the user sets, never constants in code.
- Zero-confirmation trust is per peer and granted to the LSP alone.
- Amounts are integers: millisatoshis or satoshis, the unit in the type.

## Evidence

Read on 2026-11-15, except the entries on coin reservation, Phoenix's
channel types, the zero-fee commitment proposal for mobile wallets, LDK's
anchor types, its feerate checks, LDK Node's zero-fee commitment option,
lightning/blips#65, LDK 0.3's splice depths, ldk-node#1231, bLIP-55,
ldk-node#993, bdk_wallet#259, ldk-node#1037, Optech #392, rbitcoin, LDK
Node's LSPS2 client, bLIP-52's fee formula, LDK Server's pin, LDK 0.3-rc3's
splice depth, LDK Node's chain source checks and electrs, read on
2026-11-16, and the entries on LDK Node's inbound channel type, its
SQLite store, its fail-back of an overcharged payment, its send, its
zero-reserve LSPS2 channels, its store-before-event ordering, the
wallet's LDK Node fork and the chrono advisory, read on 2026-11-17.

- bLIP-52 (LSPS2), "Flow (LSP Trusts Client Model)": "The LSP recognizes the
  next hop SCID as being a JIT channel request, and opens a 0-confirmation
  channel to the client". bkb `bkb_lookup_blip 52`.
- bLIP-52 §5, "Channel Opening And Forwarding": "The client MUST check that
  the sum of all `extra_fee`s in a single multipart payment ... is less than
  or equal to the `opening_fee`". §5 describes a channel open only; a splice
  is not part of the bLIP. bkb `bkb_lookup_blip 52`.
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
- LDK 0.2.8 has no liquidity ads or on-the-fly funding: no `will_fund`,
  `request_funding` or `will_add_htlc` in `lightning/`; `lightning-liquidity`
  implements LSPS0, LSPS1, LSPS2 and LSPS5. Read in a checkout of tag
  `v0.2.8`. LDK has discussed liquidity ads without implementing them:
  rust-lightning#4046 review (2025-09-15), "We have been discussing liquidity
  ads lately".
- Dual funding is in BOLT 2 (lightning/bolts#851, closed; LDK's
  `open_channel2` doc links the master copy of `02-peer-protocol.md`). LDK
  0.2.8 gates it behind `#[cfg(dual_funding)]`
  (`lightning/src/ln/channelmanager.rs:15936`), and the splice acceptor cannot
  contribute funds: `// TODO(splicing): Currently not possible to contribute
  on the splicing-acceptor side` (`channelmanager.rs`, `internal_splice_init`).
- LDK 0.2.8 splice depth, `lightning/src/ln/channel.rs:2607-2620`, from commit
  `9556ac046` "Require the configured minimum depth for splices" (contained in
  tag `v0.2.8`): a splice inherits zero confirmations only on a channel
  accepted from a trusted peer at zero confirmations; otherwise it needs
  `max(minimum_depth, 1)`. So the wallet locks the LSP's splices at once, and
  the LSP, which opened the channel, waits at least one block even for a
  splice only it funded. LDK 0.3 replaces this rule with per-contribution
  depths (below). Tag `v0.2.7` does not contain
  `9556ac046`; before it, the opener's splices inherited the channel's
  `minimum_depth`, which is 0 when the wallet accepted the channel at zero
  confirmations, so an LSP on 0.2.7 locks every splice at once, the wallet's
  own coins included.
- LDK Node 0.7.1 (crates.io, `rust-version = "1.85"`; its published
  `Cargo.lock` resolves `lightning` to 0.2.7) has
  `set_liquidity_source_lsps2` and `set_gossip_source_rgs`
  (`src/builder.rs:463, 421`), `splice_in` and `splice_out`
  (`src/lib.rs:1260, 1375`), and `trusted_peers_no_reserve`
  (`src/config.rs:243`). For channels from its LSPS2 LSP it sets
  `accept_underpaying_htlcs` (`src/event.rs:1248-1264`), and it fails back a
  payment whose `counterparty_skimmed_fee_msat` exceeds the fee limit
  (`src/event.rs:704-712`). Inference: neither check depends on whether the
  capacity came from an open or a splice.
- LDK Node `179b4b2` (2026-10-07, the revision LDK Server `d7e7a2e` pins)
  does not show its caller the LSPS2 quote. `receive_via_jit_channel` takes
  the amount and one `max_total_lsp_fee_limit_msat`
  (`src/payment/bolt11.rs:636-639`). Inside it LDK Node fetches the menu,
  skips quotes whose payment-size range excludes the amount or whose
  `opening_fee` overflows, and picks the cheapest. It refuses with
  `Error::LiquidityFeeTooHigh`, a variant with no fields, if that fee exceeds
  the limit, and with `Error::LiquidityRequestFailed` if no quote is left;
  the quote and the range reach only a log line
  (`src/liquidity/client/lsps2.rs:59-104`). The public `Liquidity` handle
  exposes LSPS1 alone (`src/liquidity/mod.rs:209`). LDK Node records the
  chosen quote's fee in the invoice's payment metadata and checks the skimmed
  fee against it on arrival (`src/event.rs:920-952`). The amountless
  `receive_variable_amount_via_jit_channel` takes only a ppm limit, picks the
  quote with the lowest `proportional` and ignores `min_fee_msat`
  (`lsps2.rs:139-172`). Inference: on a receive with an amount, the wallet
  can enforce its limits only as that one number, and cannot name the quote
  or the range it was refused on. Line numbers are `179b4b2`'s; main
  `c9ead4e` keeps the API, and also clamps the limit to the amount
  (`lsps2.rs:97`).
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
  resolves to, has no outpoint lock; `Wallet::cancel_tx` only "frees up the
  change address" (`bdk_wallet` `src/wallet/mod.rs:2087-2091`). Inference: a
  coin is spendable by any other transaction until the splice is broadcast
  and applied to the wallet.
- BDK added outpoint locks in bdk_wallet#259 (merged 2026-01-09; released
  in 3.0.0): `lock_outpoint`, `unlock_outpoint`, `list_locked_outpoints`,
  `list_locked_unspent` and `is_outpoint_locked`, persisted in the wallet's
  `ChangeSet`. "When a UTXO is locked, it won't be selected for a
  transaction."
- LDK Node main (`c9ead4e`, 2026-11-12) depends on `bdk_wallet` 3.2.0 but
  calls no outpoint lock (no `lock_outpoint` in `src/`). ldk-node#1037
  (tnull, open, updated 2026-11-13), "Fix wallet UTXO reuse for funding
  transactions and onchain spends", uses the locks "to close this gap for
  funding transactions and onchain spends" and covers splices in its third
  commit. jkczyz's review of 2026-11-11: locks are persisted at coin
  selection and released through LDK's `DiscardFunding` when a splice is
  dropped, and "What remains is a crash window": a crash between persisting
  the locks and LDK's next manager write leaves the outpoints locked until
  something spends them, with a startup unlock proposed as the fix.
- Phoenix has no on-chain wallet to pay fees with, and its channels are built
  around that. Eclair: "Legacy option_anchor_outputs is used for Phoenix,
  because Phoenix doesn't have an on-chain wallet to pay for fees"
  (ACINQ/eclair#2753, 2023-09-27); those HTLC transactions carry their own
  fee. Phoenix channels have since moved by splice to a custom taproot
  channel type, `phoenix_simple_taproot_channel`, with a
  `phoenix_zero_reserve` feature bit (ACINQ/eclair#3103, 2025-08-19;
  #3176, 2025-09-23). Since ACINQ/eclair#3186 (merged 2025-10-27) eclair
  holds mobile wallets' commitments at 1 sat/vB, relying on package relay,
  and notes that "mobile wallets that don't have an on-chain wallet to use
  CPFP on the commit transaction may not be able to get their commit tx
  confirmed, but that was already the case before that change since the LSP
  decides the commit feerate".
- A proposed fix for that gap: zero-fee commitments where the peer also signs
  HTLC transactions at a high feerate, so a mobile wallet can CPFP its own
  commitment through an HTLC; "Unresponsive peer without HTLCs" stays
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
  diff read 2026-11-16: "the LSP MAY satisfy an LSPS2 buy by performing a
  splice-in instead of opening a new channel. This choice does not change any
  LSPS2 messages or parameters and is transparent to the client"; "the LSP
  SHOULD splice-in the full amount of the incoming payment"; the LSP "MUST
  forward only after ... both peers have exchanged the `tx_signatures`
  message" and "MUST NOT require the `splice_locked` message before
  forwarding"; "If the client disconnects or the splice negotiation fails
  before `tx_signatures` are exchanged, the LSP MUST fail the incoming payment
  parts with `temporary_channel_failure`". tnull (2026-07-20) will take it over once LDK has worked out
  "how exactly to integrate BOLT12 with bLIP-52". ldk-node#763 (2026-01-20):
  "We shouldn't open a new channel with a client if we already have one".
  Inference: in LDK a forward that needs the spliced capacity waits for the
  splice to lock, which is why both ends lock at zero confirmations.
- LDK Server `d7e7a2e` (2026-11-12) pins LDK Node `179b4b2`
  (`ldk-server/Cargo.toml:16`), which pins `lightning` 0.3.0-rc3 at
  `d7a9806`, tag `v0.3-rc3` (LDK Node's `Cargo.toml:89`; LDK Server's
  `Cargo.lock` agrees). LDK Node main `c9ead4e` is on the
  same `lightning` revision. LDK Server sets `enable_zero_fee_commitments`
  from its config (`ldk-server/src/main.rs:160-161`), and builds its LSPS2
  service only with the `experimental-lsps2-support` feature
  (`ldk-server/Cargo.toml:40`, `main.rs:261-264`).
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
- LDK Node `179b4b2` refuses zero-fee commitments on a bitcoind chain source
  older than v29: "v26 first shipped the `submitpackage` RPC, but we need v29
  to relay ephemeral dust" (`src/chain/bitcoind.rs:173-177`). Bitcoin Core's
  own release notes are not yet checked. nixos-26.05's `bitcoind` is 31.1
  (`nix eval nixpkgs#bitcoind.version` at this repo's `flake.lock`), which
  the harness runs.
- With zero-fee commitments on, LDK Node `179b4b2` refuses an Electrum chain
  source whose server rejects `transaction_broadcast_package`; the check
  "could still accept an Electrum server running against Bitcoin Core v26
  through v28" (`src/chain/electrum.rs:323-350`). electrs 0.11.0, the
  nixos-26.05 package, serves `blockchain.transaction.broadcast_package`
  (`src/electrum.rs:389, 669`) by passing it to bitcoind's `submitpackage`.
  On the harness, the wallet's LDK Node `179b4b2` starts with zero-fee
  commitments on against electrs 0.11.0 and bitcoind 31.1.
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
  to size its anchor reserve (`src/event.rs:1560-1700`). Inference: the
  wallet accepts a `static_remotekey` or `anchors_zero_fee_htlc_tx` channel
  from the LSP, both of which carry a commitment feerate.
- LDK Node `179b4b2` fails back an inbound payment whose withheld fee is
  over the quote it bought before recording the payment: the check
  (`src/event.rs:920-952`) runs ahead of the payment store's insert
  (`src/event.rs:1079-1111`), so `fail_claimable_payment`'s update finds no
  record, and no event is queued. The only trace is a log line, until the
  wallet's fork's `PaymentReceiveFailed`, which reports it as
  `ExcessiveSkimmedFee` with the fee withheld and the limit.
- LDK's `RouteParametersConfig::max_total_routing_fee_msat` bounds the fees
  of a route and of the paths tried on its retries; "values below a few sats
  may result in some paths being spuriously ignored"
  (`lightning/src/routing/router.rs:1340-1348` at `d7a9806`). LDK Node
  `179b4b2`'s `Bolt11Payment::send` reports every failure LDK's sender
  returns but a duplicate, no route included, as `PaymentSendingFailed`, and
  records the payment as failed (`src/payment/bolt11.rs:276-298`); it refuses
  an invalid invoice or amount, and a stopped node, before that. On the harness, a node
  sending right after it starts, before its channel with the LSP is
  reestablished, fails with `RouteNotFound`.
- LDK Node `179b4b2`'s LSPS2 service opens a JIT channel with
  `create_channel_to_trusted_peer_0reserve` when `disable_client_reserve` is
  set (`src/liquidity/service/lsps2.rs:495`), documented as allowing "clients
  to try to steal your channel balance with no financial penalty, so this
  should only be set if you trust your clients" (`lsps2.rs:101-108`). LDK
  Server `d7e7a2e` exposes it as `[liquidity.lsps2_service]
  disable_client_reserve` (`contrib/ldk-server-config.toml:141-145`).
- LDK Node `179b4b2` updates its payment store before it queues the event
  for a claimed payment (`src/event.rs:1340-1393`: the store update, then
  `add_event` of `PaymentReceived`) and for a sent one (`PaymentSent` at
  `event.rs:1400-1470`), and marks a send failed before queuing
  `PaymentFailed` (`event.rs:1474-1525`). The paths that fail an inbound
  payment back mark its record failed with no event at all
  (`fail_claimable_payment`, `event.rs:679-696`). The wallet's LDK Node fork
  queues `PaymentReceiveFailed` for those (below). Inference: a wallet that
  reads the store on each event, and takes failures from that event, sees
  every settlement and every failure without polling.
- The wallet's LDK Node is `b94c8d3` on the maintainer's fork
  (`github.com/amackillop/ldk-node`, branch `inbound-payment-failed`):
  upstream `179b4b2` plus one commit, to be offered upstream, that queues
  `Event::PaymentReceiveFailed` from LDK's `HTLCHandlingFailed` with a
  `Receive` type, carrying a `PaymentReceiveFailureReason` that names LDK
  Node's own refusals, `ExcessiveSkimmedFee { counterparty_skimmed_fee_msat,
  max_total_opening_fee_msat }` among them (`src/event.rs`). It changes no
  message to a peer. LDK raises `HTLCHandlingFailed` for every inbound HTLC
  it fails back, `fail_htlc_backwards` included
  (`lightning/src/ln/channelmanager.rs:9366-9390` and
  `fail_htlc_backwards_internal` at `d7a9806`). The event is `Event` variant
  255 (`src/event.rs:411` at `b94c8d3`), clear of the numbers upstream
  assigns next: `Event`'s reader fails on a variant it does not know
  (`DecodeError::UnknownRequiredFeature`,
  `lightning/src/util/ser_macros.rs:1315` at `d7a9806`). Renumbering it
  upstream needs a drained queue or a reader that also accepts 255. The fork
  keeps a reason in memory until its event is queued
  (`src/event.rs:1640-1662`), so a replay within one run still carries it;
  after a restart a replay reports `Other`. Inference from LDK handling each
  event in turn (`process_events_body!`,
  `lightning/src/ln/channelmanager.rs:3541-3600` at `d7a9806`), unchecked on
  the harness: a part of a multi-part payment after the first, or a retry
  already queued behind the first attempt, reports `Other` or the other
  attempt's reason.
- RUSTSEC-2026-0543 (2026-09-14, informational "unmaintained", no patched
  version; chronotope/chrono#1768) marks every chrono release unmaintained,
  with jiff and time as alternatives. The wallet does not depend on chrono:
  LDK Node `179b4b2` does (`Cargo.toml:116`), for log timestamps
  (`src/logger.rs:19`), and so does lightning-liquidity at `d7a9806`
  (`Cargo.toml:32`), for LSPS0 timestamps (`src/lsps0/ser.rs:239-274`). No
  issue or pull request on either repository replaces it (GitHub search,
  2026-11-17). `deny.toml` ignores the advisory by ID and bans chrono under
  any other parent; both go when LDK drops chrono.
- LDK Node `179b4b2`'s SQLite store comes from `rusqlite` 0.31 with SQLite
  bundled (`Cargo.toml:109`), and the SQLite it bundles is under
  RUSTSEC-2026-0459, fixed in `libsqlite3-sys` 0.39 for `rusqlite` 0.41. Its
  filesystem store (`build_with_fs_store`, `src/builder.rs:791`) needs no
  SQLite; the wallet uses it.
- LDK 0.3 (branch `0.3`, `19d8185`, 2026-11-16) splits the splice depth by
  contribution. `ChannelConfig::inbound_splice_min_depth` is for "a splice
  which we do not contribute any inputs or outputs to" and
  `outbound_splice_min_depth` for one "which we contribute inputs or outputs
  to", both defaulting to 6 (`lightning/src/util/config.rs:650-665`). The
  effective depth is the maximum over the sides that contribute, starting
  from 0 (`splice_minimum_depth`, `lightning/src/ln/channel.rs:5125-5140`).
  "Setting this to zero means ... RBFing splices will not be possible", and
  RBF is refused when either is 0 (`channel.rs:13423-13429`).
- ldk-node#1231, "Bump LDK to v0.3.0-rc4", open, opened 2026-11-11: "LDK's
  new splice min-depth `ChannelConfig` fields are filled with their
  defaults". The defaults are 6 (LDK 0.3 entry above).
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
- rbitcoin README, read 2026-11-16: a "Bitcoin full node in Rust aimed at
  production server-side use" with "in-process Electrum + optional Esplora
  REST" and "a pure-Rust consensus/script path"; version 0.9.99, published
  release 0.9.0, "1.0 is where further hardening, a support window, and
  signed release binaries are planned"; "first-party code is AI-written";
  not "Production multi-tenant Electrum or 'drop-in Core'"; MIT OR
  Apache-2.0. tnull (ldk-server#310, 2026-10-29) "started a branch to add
  rbitcoin as a chain source to LDK Node". TheBlueMatt
  (rust-esplora-client#238, 2026-10-26) on dropping "support for oldschool
  esplora after we get a spec that makes sense, especially if we can get
  rbitcoin to do whatever the New Thing is".
- orange-sdk `main` at `4acb3bc` (2026-11-05): not on crates.io; last tag
  `v0.1.0-alpha.1` (2025-09-15); builds its Spark wallet with
  `spark_config: None`, i.e. the default hosted operators on every network.

## Open Questions

- **The LSP's patches.** Coin reservation for opens and splices, which
  ldk-node#1037 adds, and the splice branch of the LSPS2 service, which
  ldk-node#763 tracks, gated on lightning/blips#65. Settled when #1037 merges
  with its crash window closed and the LSPS2 splice branch lands in LDK
  Node; the LSP carries its own patch for either until then.
- **The quote in a liquidity refusal.** LDK Node picks the LSPS2 quote and
  checks the wallet's limit itself, and refuses without saying what the LSP
  asked or which payment sizes it serves (Evidence), so the user cannot tell
  how far to raise the limit or change the amount.
  Settled by an LDK Node client API that returns the `opening_fee_params`
  menu and buys a chosen quote, upstream or as the wallet's patch.
- **Splice depths through LDK Node.** The revision both ends pin is on LDK
  0.3-rc3, which has no splice depth fields (Evidence). LDK Node's open PR
  bumping to rc4 fills them with their defaults, 6 and 6 (ldk-node#1231), so
  the LSP would wait six blocks on its own splices. Settled by a revision of
  LDK Node and LDK Server that exposes the fields, or by a patch that does,
  before the first splice.
- **Splices that cannot be RBFed.** With either splice depth at 0, LDK refuses
  to RBF a splice. A splice broadcast at too low a feerate can then only be
  bumped by CPFP on its change. Settled by the force-close and fee specs.
- **Claiming a received payment without coins.** If the LSP goes silent
  holding a payment the wallet has claimed, the wallet must confirm its
  commitment and its HTLC-success transaction before the payment's expiry.
  t-bast's proposal has the LSP also sign HTLC transactions at a high
  feerate, so the wallet can pay for its own child transaction from an HTLC
  (Delving Bitcoin 1453). Both ends are ours, so it can ship before it is a
  bLIP. Settled by a spec for force-closes, and by whether LDK can carry the
  extra signatures.
- **Relay of zero-fee commitments.** A feerate-0 TRUC commitment and its
  pay-to-anchor child must relay as a package through the LSP's node, which
  broadcasts it. LDK Node requires Bitcoin Core v29 for it (Evidence).
  Settled by a force-close on the harness that confirms through the LSP's
  node.
- **Refusing a channel that is not zero-fee.** LDK Node accepts the LSP's
  channel whatever its type (Evidence), so a channel with a commitment
  feerate would bring back the disagreement this spec rejects. Settled by an
  LDK Node hook that refuses an inbound channel by type, or a check once the
  channel exists and what the wallet does on a mismatch.
- **The main revision.** Both ends pin LDK Node `179b4b2` (Evidence). Most of
  the Evidence on LDK Node reads 0.7.1; every claim it makes is re-read at
  `179b4b2`, coin selection first.
- **On-chain receive at zero confirmations.** A splice-in of the wallet's own
  coins waits for the LSP's depth. Phoenix avoids this with swap-in-potentiam
  addresses that the user cannot spend alone before a timeout. Settled by a
  spec for on-chain receive.
- **Recovery from the seed alone.** Channel state cannot be rebuilt from the
  seed. Which backup the wallet keeps (LDK peer storage with the LSP, a
  static channel backup, or a copy of the state elsewhere), and what a user
  with only the seed recovers, needs its own spec.
- **Chain source.** Which implementation and protocol. Candidates: Bitcoin
  Core with an Electrum server in front of it, or rbitcoin, which serves
  Electrum and Esplora REST itself. rbitcoin is pre-1.0 with its own
  consensus code, so whether the LSP's node may rely on it, or only the
  wallets' sync, is part of the question. Settled by running both on regtest
  in the harness, and by checking that the LSP's node relays a feerate-0
  TRUC package.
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
- **Trampoline.** Phoenix routes through its LSP and needs no gossip. Whether
  LDK's trampoline support would let the wallet skip RGS is unchecked.
