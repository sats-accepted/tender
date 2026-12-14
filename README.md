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

## Development

Everything runs in the Nix dev shell (`nix develop`), through `just`:

```sh
just check     # the full validation
just e2e       # end-to-end scenarios, each on a regtest network in Docker
```

To drive a wallet by hand on a regtest network of its own:

```sh
just net-up            # bitcoind, Electrum and Esplora servers, the LSP, a payer, an RGS server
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
`.bin/`. Give the daemon that signet's Electrum server, RGS server and
LSP, as flags or their `TENDER_` variables (`tenderd --help`):

```sh
just binaries
export TENDER_NETWORK=signet TENDER_DATA_DIR=<dir>
.bin/tenderd/bin/tenderd init        # create the signet wallet, once
.bin/tenderd/bin/tenderd --electrum-url tcp://<host>:<port> --rgs-url <url> \
    --lsp-node-id <node id> --lsp-address <host>:<port>
.bin/tender/bin/tender balance       # in another shell, with TENDER_NETWORK=signet
```

`just` lists every recipe.

## License

MIT OR Apache-2.0, at your option.
