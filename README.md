# Tender

Tender is self-custodial Lightning for merchants, in the tools they already
use: a point of sale, a shop, or a platform's plugin. An integrator builds
each one on Tender's library. Tender and the LSP never hold the user's funds
or keys. [Spec 00](specs/00-overview.md#what-the-defaults-trust) says what the
defaults trust the LSP with, and when funds are at stake.

The goal is that getting paid just works. The wallet opens one channel to an
LSP, at zero confirmations, on the first receive. After that, splicing grows
the channel. On-chain funds splice into it and on-chain sends splice out of
it, so the user sees one balance and never manages a channel. Lightning comes
from [LDK Node](https://github.com/lightningdevkit/ldk-node). Inbound
liquidity comes from an LSP that runs
[LDK Server](https://github.com/lightningdevkit/ldk-server), and the wallet
buys it over LSPS2 (bLIP-52).

**Status: in development, on regtest. It has run on a signet.** Do not use
it with mainnet funds.

## Reading

- [`docs/index.html`](docs/index.html) explains how Tender is put together and
  why, and links the specs and the code. Open it in a browser from a checkout.
- [`specs/`](specs/) holds the rules, one spec per mechanism. Start at
  [`specs/00-overview.md`](specs/00-overview.md).
- [`AGENTS.md`](AGENTS.md) holds the priorities and the conventions that every
  change follows.

## Layout

- `tender-core`: the pure core, with amounts, limits, and rules. It does not
  do I/O.
- `tender-ldk-engine`: the internal LDK and BDK engine, extracted from LDK
  Node and trimmed to the stores, Esplora chain source, and LSPS2 client
  Tender uses.
- `tender-node`: the library, which wraps `tender-ldk-engine`. The daemon
  embeds it, as an app would.
- `tender-daemon`: `tenderd`, which runs the library and serves an HTTP API
  on a Unix socket.
- `tender-cli`: `tender`, a command-line client of that API.
- `tender-web`: `tender web`, a bridge on `127.0.0.1` that serves a web page
  of the wallet and lets the page's requests into the API. The page shows the
  balance, channels, and activity feed, and it makes invoices and addresses.
  The bridge forwards a send only if you pass `--allow-send`. With that flag,
  the page also pays a BOLT 11 invoice, Lightning Address, or LNURL (including
  sending all), sends on chain, bumps the fee of an unconfirmed on-chain
  send, and closes the channel. The wallet's balance is the only limit on a
  session that can send. The page is TypeScript, in `crates/web/page`. `tsc`
  compiles it without a bundler or npm.
- `tender-api`: the API's wire types, which the daemon and the CLI share.
- `tender-regtest`: a regtest network in Docker, with an LSP, a payer, and an
  RGS server.
- `tender-e2e`: the end-to-end scenarios, which run `tender` and `tenderd` on
  that network.

## Embedding the library

An app depends on `tender-node` from git. `tender-node`'s features pick LDK
Node's stores ([spec 04](specs/04-store.md), [spec 05](specs/05-vss-lease.md),
[spec 06](specs/06-freshness.md)) and TLS provider. `storage-sqlite` and
`aws-lc-rs` are on by default, and `storage-vss` is on request. Without
`aws-lc-rs`, the app installs a rustls provider before the start
([spec 01, Start](specs/01-surfaces.md#start)). `compact-graph` is off by
default and is for a device with little RAM. It lays out LDK's network graph
for small size instead of for cache lines, and it has no other effect. Cargo
unifies features across the app, so the feature applies to the one `lightning`
that every crate in the app uses
([spec 00, External evidence](specs/00-overview.md#external-evidence)).

An app that has its own TLS provider and keeps LDK Node's state in VSS turns on
`storage-vss`:

```toml
[dependencies]
tender-node = { git = "https://github.com/sats-accepted/tender", rev = "<commit>", default-features = false, features = ["storage-vss"] }
```

It starts with `Wallet::start_with_vss`, which builds the store from a
`VssConfig`, takes [spec 05](specs/05-vss-lease.md)'s lease and releases it on a
clean stop. The store needs a `vss-server` that implements the lease. An empty
store opens only with `VssStartMode::InitializeEmpty`. The app passes a
lease-loss callback, and unless it builds with `panic = "abort"` it must halt
from that callback. `VssConfig` also takes a `FreshnessCell`, which lets a later
start refuse a rolled-back store ([spec 06](specs/06-freshness.md)). `tenderd`
has no VSS flags yet.

A store that you pass to `Wallet::start_with_store` must keep [spec 04's
contract](specs/04-store.md#contract-for-a-hosts-own-kvstore) for a host's own
store. Item 1 comes first: one exclusive writer session, so that no earlier
instance's write or delete can still commit once the wallet starts. A
`VssStore` that the app builds itself meets that item with the same lease, and
takes the `store_id` that `Mnemonic::vss_store_id` gives. For that store the
wallet does not release the lease, and it refuses a force-close.

Cargo reads `[patch]` only from the root of the workspace that it builds. The
app's root `Cargo.toml` therefore needs every `[patch.crates-io]` entry in this
repository's root `Cargo.toml` except the one for `tender-workspace-hack`.
`crates/ldk-engine` needs those forks to build. `tender-core`'s
bitcoin-payment-instructions needs `lightning` and `lightning-invoice` at
`crates/ldk-engine`'s revision so that `Bolt11Invoice` is one type. `just
check-embedder-graph` inspects the dependency graphs of such an app, with and
without `compact-graph`. It fails if any lightning crate resolves twice. It
also fails if `lightning` has `compact-graph` when the app does not ask for it,
or lacks it when the app does.

The app must not turn on the `std` feature of bitcoin-payment-instructions.
`check-embedder-graph` checks that the app above, with only `tender-node` as
its dependency, leaves the feature off. A dependency that the app adds could
still turn it on. With the feature on, the parser uses its own clock to refuse
an expired invoice, and it does not identify the invoice. A send that you retry
after its invoice expired is then refused as expired. Without the feature, the
retry gets the send that it repeats as its answer
([spec 01, The API](specs/01-surfaces.md#the-api)).

`tender-workspace-hack` does not need a patch. Outside this workspace, Cargo
takes its empty stub from crates.io. As a result, the features that this
workspace turns on for its own builds stay out of the app. These are both
stores, `aws-lc-rs`, and the binaries' tokio, rustix, and hyper features.

## Development

Run everything through `just` in the Nix dev shell (`nix develop`):

```sh
just pre-commit # fast local commit gate (run by the pre-commit hook)
just check      # full hermetic validation and merge gate
just e2e        # end-to-end scenarios, each on a regtest network in Docker
just e2e-faults # scenarios that fail or hold store calls, against a tenderd built with fault-injection
```

Run the test suites of the upstream forks (`ldk-node`, `ldk-server`,
`rust-lightning`, `bdk`) in `nix develop <path-to-this-repo>#fork`
(`devShells.fork`). That shell exports pinned `bitcoind` and `electrs`
binaries.

To drive a wallet by hand on a regtest network of its own:

```sh
just net-up 30         # bitcoind, an Esplora server, the LSP, a payer, an RGS server, a miner
just tenderd init      # create a wallet, once
just tenderd           # run the daemon, until Ctrl-C
just tender balance    # in another shell
just tender pay '<text>' [<msat>|--all] [--fee-priority low|medium|high | --fee-rate <sat/vB> [--below-estimate]]  # pay an invoice, Lightning Address, LNURL or address (msat, unlike net-pay's sats)
just tender bump <id> <sat/vB>  # fee-bump a confirming on-chain send; decimals such as 0.5 work
just tender close [--force --yes]  # close the channel, cooperatively unless forced
just tender recover [--fee-rate <sat/vB>] [--dry-run]  # after a restore, sweep channels the LSP force-closed
just tender invoices [--cursor <token>]  # a page of invoices, newest first
just tender activity [--cursor <token>]  # a page of every change to the balance
just web               # serve the web page; enter the code it prints
just web --allow-send  # the same, and let the page send
just net-pay '<text>'  # pay an invoice, as its QR code or the page gives it
just net-pay '<address>' 50000  # pay an on-chain address, in sats
just net-down
```

`net-up 30` mines a block every 30 seconds. `just net-up` without an argument
does not run a miner, and it removes a miner that is already running.
`just net-mine` mines by hand. If a network's containers have stopped, the next
`net-up` replaces the network, including its wallet. The exception is an LSP
that you stopped with `just net-stop lsp`. `net-up` leaves it stopped until
you run `just net-start lsp`. Meanwhile, `net-mine`, `net-bitcoin-cli`,
`net-pay` to an address, `just tender`, `tenderd`, and `web` still work. A
start may move the LSP's port, so restart `tenderd` after it. Keep the text for
`net-pay` in single quotes, because the shell treats a `?` in it as a glob.

The recipes set `TENDER_NETWORK=regtest`. Outside the recipes, `tenderd` and
its `init`, `restore`, and `show-seed` commands take the network as `--network`
(or `TENDER_NETWORK`). The network is `regtest` or `signet`, and there is no
default. Each network's wallet lives in its own directory under `--data-dir`.

To run a wallet on a signet, run `just binaries`, which builds both binaries
into `.bin/`. Give the daemon that signet's Esplora server, RGS server, and
LSP, as flags or as their `TENDER_` variables (`tenderd --help`):

```sh
just binaries
export TENDER_NETWORK=signet TENDER_DATA_DIR=<dir>
.bin/tenderd/bin/tenderd init        # create the signet wallet, once
.bin/tenderd/bin/tenderd --esplora-url <url> --rgs-url <url> \
    --lsp-node-id <node id> --lsp-address <host>:<port>
.bin/tender/bin/tender balance       # in another shell, with TENDER_NETWORK=signet
```

`just` lists every recipe.

## License

MIT OR Apache-2.0, at your option.
