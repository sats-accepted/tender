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
- `tender-api`: the API's wire types, shared by the daemon and the CLI.
- `tender-regtest`: a regtest network in Docker, with an LSP, a payer and an RGS server.

## Embedding the library

An app depends on `tender-node` from git and picks LDK Node's stores
([spec 04](specs/04-store.md), [spec 05](specs/05-vss-lease.md),
[spec 06](specs/06-freshness.md)) and TLS provider by its features:
`storage-sqlite` and `aws-lc-rs` by default, `storage-filesystem` and
`storage-vss` on request. Without `aws-lc-rs`, the app installs a rustls
provider before the start ([spec 01, Start](specs/01-surfaces.md#start)).

An app with its own TLS provider that keeps LDK Node's state in VSS, and
so starts with `Wallet::start_with_store`:

```toml
[dependencies]
tender-node = { git = "https://github.com/sats-accepted/tender", rev = "<commit>", default-features = false, features = ["storage-vss"] }
```

Cargo reads `[patch]` only from the root of the workspace it builds, so
the app's root `Cargo.toml` needs patches of its own:

- Every `[patch.crates-io]` entry in this repository's root `Cargo.toml`
  but `tender-workspace-hack`'s: LDK Node's fork needs those forks to
  build.
- `tender-workspace-hack`, until its empty stub is on crates.io. Every
  other crate here requires it from crates.io, and this repository's root
  points that requirement at the crate that turns on the features the
  whole workspace uses: all three stores, `aws-lc-rs`, and the binaries'
  tokio, rustix and hyper features. Outside this workspace Cargo looks
  for it on crates.io, so until the stub is published there the app
  supplies an empty crate of its own:

```toml
# tender-workspace-hack/Cargo.toml, beside an empty src/lib.rs; the
# version is the one tender-node requires
[package]
name = "tender-workspace-hack"
version = "0.1.0"
edition = "2024"
```

```toml
[patch.crates-io]
tender-workspace-hack = { path = "tender-workspace-hack" }
```

Once the stub is published, drop that patch: Cargo takes the stub from
crates.io, and the workspace's features stay out either way.

## Development

Everything runs in the Nix dev shell (`nix develop`), through `just`:

```sh
just pre-commit # fast local commit gate (run by the pre-commit hook)
just check      # full hermetic validation and merge gate
just e2e        # end-to-end scenarios, each on a regtest network in Docker
```

To drive a wallet by hand on a regtest network of its own:

```sh
just net-up            # bitcoind, an Esplora server, the LSP, a payer, an RGS server
just tenderd init      # create a wallet, once
just tenderd           # run the daemon, until Ctrl-C
just tender balance    # in another shell
just net-down
```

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
