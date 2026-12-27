# Tender

Self-custodial Lightning for merchants, in the tools they already use: a
point of sale, a shop, a platform's plugin, each built by an integrator on
Tender's library. Neither Tender nor the LSP ever holds the user's funds or
keys; what the defaults trust the LSP with, and when funds are at stake, is
in [spec 00](specs/00-overview.md#what-the-defaults-trust).

Getting paid should just work. One channel to an LSP, opened at zero
confirmations on the first receive and grown by splicing from then on.
On-chain funds splice into it and on-chain sends splice out of it, so the
user sees one balance and never manages a channel. Lightning
comes from [LDK Node](https://github.com/lightningdevkit/ldk-node), and
inbound liquidity from an LSP running
[LDK Server](https://github.com/lightningdevkit/ldk-server), bought over
LSPS2 (bLIP-52).

**Status: in development, on regtest; it has run on a signet.** Do not use
it with mainnet funds.

## Reading

- [`docs/index.html`](docs/index.html), opened in a browser from a checkout,
  explains how it is put together and why, and links the specs and the
  code.
- [`specs/`](specs/) holds the rules, one spec per mechanism, starting at
  [`specs/00-overview.md`](specs/00-overview.md).
- [`AGENTS.md`](AGENTS.md) holds the priorities and the conventions every
  change follows.

## Layout

- `tender-core`: the pure core, amounts, limits and rules, with no I/O.
- `tender-node`: the library, wrapping LDK Node; the daemon embeds it, as an
  app would.
- `tender-daemon`: `tenderd`, which runs the library and serves an HTTP API
  on a Unix socket.
- `tender-cli`: `tender`, a command-line client of that API.
- `tender-web`: `tender web`, a bridge on `127.0.0.1` that serves a web page
  of the wallet and admits its requests to the API. The page shows the
  balance, channels and activity feed and makes invoices and addresses. With
  `--allow-send`, which alone makes the bridge forward a send, it also pays a
  BOLT 11 invoice. A session that can send is bounded only by the wallet's
  balance. The page is TypeScript, in `crates/web/page`, compiled by `tsc` with
  no bundler and no npm.
- `tender-api`: the API's wire types, shared by the daemon and the CLI.
- `tender-regtest`: a regtest network in Docker, with an LSP, a payer and an RGS server.

## Embedding the library

An app depends on `tender-node` from git and picks LDK Node's stores
([spec 04](specs/04-store.md), [spec 05](specs/05-vss-lease.md),
[spec 06](specs/06-freshness.md)) and TLS provider by its features:
`storage-sqlite` and `aws-lc-rs` by default, `storage-vss` on request. Without
`aws-lc-rs`, the app installs a rustls provider before the start
([spec 01, Start](specs/01-surfaces.md#start)). `compact-graph`, off by
default, is for a device with little RAM: it lays LDK's network graph out
for size rather than cache lines and changes nothing else. Cargo unifies
features across the app, so it applies to the one `lightning` every crate
in the app uses ([spec 00, Evidence](specs/00-overview.md#evidence)).

An app with its own TLS provider that keeps LDK Node's state in VSS, and
so starts with `Wallet::start_with_store`:

```toml
[dependencies]
tender-node = { git = "https://github.com/sats-accepted/tender", rev = "<commit>", default-features = false, features = ["storage-vss"] }
```

Such an app builds its `VssStoreBuilder` with the `store_id` that
`Mnemonic::vss_store_id` gives.

A store passed to `Wallet::start_with_store` must keep [spec 04's
contract](specs/04-store.md#contract-for-a-hosts-own-kvstore) for a host's
own store, item 1 first: one exclusive writer session, so that no earlier
instance's write or delete can still commit once the wallet starts. A
`VssStore` meets that only once [spec 05](specs/05-vss-lease.md)'s lease
fences other clients of its store ID, which it does not yet: until then,
run one instance per store ID.

Cargo reads `[patch]` only from the root of the workspace it builds, so
the app's root `Cargo.toml` needs every `[patch.crates-io]` entry in this
repository's root `Cargo.toml` but `tender-workspace-hack`'s: LDK Node's
fork needs those forks to build, and `tender-core`'s
bitcoin-payment-instructions needs `lightning` and `lightning-invoice` at
LDK Node's revision so that `Bolt11Invoice` is one type. `just
check-embedder-graph` inspects the dependency graphs of such an app, with
and without `compact-graph`, and fails if any lightning crate resolves
twice or if `lightning` has `compact-graph` other than when the app asks
for it.

The app must not turn on bitcoin-payment-instructions' `std` feature.
`check-embedder-graph` checks that the app above, with only `tender-node` as
its dependency, leaves it off; a dependency the app adds could still turn it
on. With it on, the parser refuses an expired invoice by its own clock and
names none, so a send retried after its invoice expired is refused as expired
instead of answered with the send it repeats
([spec 01, The API](specs/01-surfaces.md#the-api)).

`tender-workspace-hack` needs no patch: outside this workspace Cargo takes
its empty stub from crates.io, so the features this workspace turns on for
its own builds (both stores, `aws-lc-rs`, and the binaries' tokio, rustix
and hyper features) stay out of the app.

## Development

Everything runs in the Nix dev shell (`nix develop`), through `just`:

```sh
just pre-commit # fast local commit gate (run by the pre-commit hook)
just check      # full hermetic validation and merge gate
just e2e        # end-to-end scenarios, each on a regtest network in Docker
just e2e-faults # scenarios that fail or hold store calls, against a tenderd built with fault-injection
```

Upstream fork test suites (`ldk-node`, `ldk-server`, `rust-lightning`, `bdk`)
run in `nix develop <path-to-this-repo>#fork` (`devShells.fork`), which
exports pinned `bitcoind` and `electrs` binaries.

To drive a wallet by hand on a regtest network of its own:

```sh
just net-up 30         # bitcoind, an Esplora server, the LSP, a payer, an RGS server, a miner
just tenderd init      # create a wallet, once
just tenderd           # run the daemon, until Ctrl-C
just tender balance    # in another shell
just tender pay '<text>' [<msat>|all] [--fee-rate <sat/vB> [--below-estimate]]  # pay an invoice or address (msat, unlike net-pay's sats)
just tender bump <id> <sat/vB>  # fee-bump a confirming on-chain send
just tender invoices [--cursor <token>]  # a page of invoices, newest first
just tender activity [--cursor <token>]  # a page of every change to the balance
just web               # serve the web page; enter the code it prints
just web --allow-send  # the same, and let the page send
just net-pay '<text>'  # pay an invoice, as its QR code or the page gives it
just net-pay '<address>' 50000  # pay an on-chain address, in sats
just net-down
```

`net-up 30` mines a block every 30 seconds. `just net-up` alone runs no miner,
and removes one already running; `just net-mine` mines by hand. A network
whose containers have stopped is replaced, wallet and all, by the next
`net-up`, except for an LSP stopped with `just net-stop lsp`: `net-up` leaves it
stopped until `just net-start lsp`. Meanwhile `net-mine`, `net-bitcoin-cli`,
`net-pay` to an address, `just tender`, `tenderd` and `web` still work. A start
may move the LSP's port, so restart `tenderd` after it. Keep the text for `net-pay` in single quotes: a `?` in it is a glob
to the shell.

The recipes set `TENDER_NETWORK=regtest`. Outside them, `tenderd` and its
`init`, `restore` and `show-seed` take the network as `--network` (or
`TENDER_NETWORK`), `regtest` or `signet`, with no default; each network's
wallet lives in its own directory under `--data-dir`.

To run a wallet on a signet, `just binaries` builds both binaries into
`.bin/`. Give the daemon that signet's Esplora server, RGS server and
LSP, as flags or their `TENDER_` variables (`tenderd --help`):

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
