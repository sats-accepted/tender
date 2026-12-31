# Spec 02: Keys, the mnemonic and recovery

## Motivation

Every key the wallet holds derives from one secret: the node's key, the
on-chain wallet's, and every channel's. A user who keeps that secret keeps
the wallet's on-chain funds and the means to claim its side of the channel
once the LSP closes it. A user who keeps nothing else loses what only the
channel's state can claim. This spec says what the secret is, where it is
kept, how a user writes it down and restores from it, and what comes back
from it alone.

Phoenix sets the bar here as elsewhere (spec 00). The user writes down twelve
words once. The wallet shows them when it is created and on request after.
There is no passphrase to remember, and a wallet that has been created starts
without asking for anything.

**Rejected: LDK Node's raw seed file.** LDK Node writes 64 random bytes on
first start. A BIP39 seed is the output of PBKDF2 over a mnemonic, so 64
arbitrary bytes have no mnemonic (External evidence). The seed could only be
shown as hex, which no user copies by hand without error.

**Rejected: generating the mnemonic on the first start.** No one watches a
daemon that a service manager starts, so the wallet would hold funds under a
phrase nobody has seen. As with other wallets, you create or restore the
wallet first, and only then start it.

**Rejected for now: the mnemonic encrypted at rest.** The daemon starts
unattended, from a service manager after a reboot. A passphrase needs either
a person at every start or a credential stored where the daemon can read it.
Encryption at rest is wanted. How it works with an unattended start is in
Open questions.

**Rejected: the OS keyring.** On Linux the keyring is the Secret Service over
the session's D-Bus, and a login unlocks it. A daemon that a service manager
starts at boot has no session to ask. On a phone the mnemonic belongs in the
platform's keystore, and that surface's spec chooses it.

**Rejected: a BIP39 passphrase.** It has the same cost for an unattended start
as encryption. BIP39 also makes every passphrase yield a valid wallet
(External evidence), so a mistyped passphrase at restore shows an empty
wallet and no error.

**Rejected: one mnemonic for every network.** LDK Server keeps one seed beside
its networks' directories (spec 01, External evidence). The node key does not
depend on the network (What the mnemonic determines). One mnemonic would
therefore give a wallet the same node ID on every network, and a test wallet's
file would be the one a mainnet wallet spends from. A mnemonic per network
keeps each network's keys apart, and a test network's file is never a mainnet
seed (AGENTS.md, Networks).

**Rejected: show-seed through the API.** The API never returns key material
(spec 01, Boundaries & constraints). If it did, every client that can open the
socket could read the seed.

**Rejected: peer storage with the LSP, for now.** With BOLT 1's
`option_provide_storage`, the LSP would keep an encrypted copy of the wallet's
channel state and hand it back on reconnect. In LDK 0.3 the sending side is
compiled only under a `peer_storage` cfg that its CI sets. The storing side
accepts 1 KiB, although BOLT 1 lets a peer send 65531 bytes. Nothing reads a
channel back from a retrieved copy (External evidence). Peer storage needs
three LDK changes before it backs anything up.

**Rejected: a static channel backup.** An SCB records the peer, the funding
outpoint and the channel's keys id, so a restored node can ask the peer to
force-close and sign for its output. The wallet has one peer, named in its
configuration, and the output's key is one of a fixed set from the seed
(External evidence). The seed lacks only the keys id, and signing by the
static key's index makes it unneeded (Recovering force-closed channels from
the seed). An SCB would be a second backup that the user keeps current
at every channel open, and it would give only what that API gives from the
seed alone.

## Behaviour

### The mnemonic

- The wallet's secret is a BIP39 mnemonic from the English word list, with no
  BIP39 passphrase. The wallet generates 12 words. A restore takes any valid
  phrase of 12 to 24 words, so a phrase from another wallet keeps its length.
  The node's entropy is the mnemonic's 64-byte BIP39 seed, and every key below
  derives from it. The seed is derived lazily once per `Mnemonic`, cached in
  boxed zeroised storage so that moving a `Mnemonic` never copies the seed
  bytes, and handed to LDK Node via `NodeEntropy::from_seed_bytes`. This
  matches `NodeEntropy::from_bip39_mnemonic` with no passphrase (External
  evidence).
- The mnemonic lives in the network's directory of the data dir (spec 01, The
  data dir) as the file `mnemonic`: the phrase and a newline, mode 0400, in a
  directory that init and restore leave 0700. Each network has its own. Below,
  "the data dir" is the network's directory, `<data_dir>/<network>/`.
- The library's start takes the mnemonic as a value, or reads `mnemonic` in
  the data dir itself for a host that keeps it there. A host builds a mnemonic
  from a phrase, or directly from raw BIP39 entropy (16, 20, 24, 28 or 32
  bytes) without passing through a phrase string. The mnemonic and temporary
  phrase buffers are zeroised on drop.
- The daemon has the library's start read `mnemonic` from the data dir. The
  start reads the file before the wallet takes the store's lock (spec 04) or
  remote lease (spec 05) or opens its records, so a file that this read
  refuses leaves the data dir as it was. Under the local lock the start reads
  the file again, through the locked canonical path (spec 04, Local
  single-instance lock), and builds the node from that second read. A link or
  working directory that moved in between therefore cannot put one directory's
  mnemonic over another's store.
- A file whose mode lets other users read or write it (any group or other bit
  set) refuses the start before its phrase is read, and the error names the
  file and its mode. The mode is that of the opened file, so the check and the
  read are of one file. The check covers the mode alone. It does not check the
  file's owner or the data dir's mode (Open questions).
- A file that is not a valid phrase refuses the start, naming the file and
  what is wrong: the position of a word not in the list, a word count other
  than 12 to 24 in threes, or a checksum that does not match. The error never
  names a word.
- A start refuses, naming the file:
  - a data dir holding LDK Node's raw `seed` file, which has no mnemonic;
  - a data dir with no `mnemonic`, naming `tenderd init` and
    `tenderd restore`. A start never makes one.
- Nothing but init and restore writes `mnemonic`, and neither replaces one.
- Once a node has been built in the data dir, a start given another mnemonic
  is refused at the build, before the node starts. LDK Node loads its on-chain
  wallet only with the descriptors it was made with, and LDK loads its channel
  state only with the node key it was written under (External evidence).

### Creating a wallet: init and restore

- `tenderd init` generates a 12-word mnemonic from the operating system's
  randomness.
- `tenderd restore` reads a phrase from standard input. When standard input is
  a terminal, it reads one line with echo off, and it discards what is pending
  there as echo goes off and comes back on. Otherwise it reads up to 1 KiB.
- Each takes `--network` and `--data-dir` as the daemon does, acts on that
  network's directory alone, names the network in what it prints, and does not
  start the node.
- Each refuses, naming the data dir, unless the data dir is missing or holds
  nothing but the wallet's lock file and `mnemonic.tmp`. Each holds the lock
  while it writes. A data dir with a node store and no `mnemonic` is refused
  with the rest, because a new mnemonic would not match its channels.
- Each creates the data dir 0700, and `<data_dir>` 0700 with it if missing, or
  sets an existing data dir 0700. It then removes a `mnemonic.tmp` that an
  earlier run left, writes the mnemonic to a new `mnemonic.tmp`, syncs it,
  renames it to `mnemonic` and syncs the directory. A start never reads a
  partial file.
- Init then prints the words, numbered, if standard output is a terminal, as
  show-seed does. Otherwise it prints no word and names show-seed. The words
  are printed only once they are on disk.
- The first start after a restore runs the node on the restored mnemonic. LDK
  Node's first sync of a node with no sync behind it is a full scan of the
  on-chain wallet (External evidence).

### Show-seed

- `tenderd show-seed` takes `--network` and `--data-dir` as the daemon does,
  names the network, and prints the words of that network's mnemonic,
  numbered, to standard output. It refuses before it reads the file unless
  standard output is a terminal, and it refuses a file open to other users as a
  start does.
- It reads the file without the data dir's lock, whether or not a daemon runs
  on the data dir: reading changes nothing a running node depends on.
- The file's mode keeps every other user out, and the check above holds the
  file to that. The terminal check keeps the phrase out of pipes, files and the
  output of a process that captures it.

### What the mnemonic determines

LDK Node turns the BIP39 seed into a BIP32 master key for the configured
network (External evidence):

| Key | Derived from | Recovered from the mnemonic alone |
|---|---|---|
| The on-chain wallet | BIP84, `m/84'/coin'/0'/{0,1}/*` of the master key | Yes, by scanning the chain |
| The node key | `m/0'` of LDK's `KeysManager`, seeded with the master key's private key | Yes |
| The payment key of each channel's `to_remote` output | One of 1000 keys at `m/8'/i'` of the `KeysManager` | The set, yes; which channel used which, no |
| The other channel keys (funding, revocation, delayed payment, HTLC) | The `KeysManager`'s channel key and a per-channel id from the clock at the node's start | No |
| The inbound payment key, the peer storage key | `m/5'` and `m/6'` of the `KeysManager` | Yes |

The node key does not depend on the network. The on-chain wallet's coin type
does (`0'` on mainnet, `1'` on the test networks). A BIP84 wallet elsewhere
that is restored from the same mnemonic sees the on-chain funds (inference:
both follow BIP39 and BIP84). No other implementation derives the Lightning
keys.

### Recovery from the mnemonic alone

What a restored wallet gets back depends on what the channel was doing when the
state was lost:

- **On-chain funds.** Every output to the on-chain wallet comes back, including
  the outputs of a cooperative close and the sweeps of a force-close that
  happened before the loss. LDK Node pays both to addresses of its on-chain
  wallet, and keeps revealed addresses within its full scan's stop gap, which
  the wallet leaves at LDK Node's default (External evidence).
- **An open channel, the LSP reachable.** The restored node connects to the LSP
  at start and has no channel. The LSP sends `channel_reestablish` for the
  channel it has. LDK answers a reestablish for a channel it does not know with
  one whose commitment numbers are 0, and BOLT 2 has the LSP fail the channel
  and broadcast its latest commitment (External evidence). The wallet's balance
  in that commitment pays the `to_remote` output, a P2WPKH to one of the 1000
  static payment keys. The restored node does not watch those scripts, so the
  balance comes back when the user asks for a recovery (below).
- **HTLCs pending at the loss.** Claiming an HTLC output needs the channel's
  HTLC key, which the mnemonic does not give, so the wallet cannot claim one.
  An incoming HTLC returns to the LSP at its expiry (inference).
- **A cooperative close after the loss.** None. It needs the wallet's signature
  with the channel's funding key, which the mnemonic does not give. The only
  close is the LSP's force-close above.
- **A splice in flight.** A splice changes only the funding key: neither
  `splice_init` nor `splice_ack` carries a payment basepoint (BOLT 2), so the
  `to_remote` key is the channel's from its open. The LSP's latest commitment
  spends the splice's output and confirms only after the splice does (spec 00,
  Failure modes). The balance then pays the same static script.
- **The LSP gone for good.** Nothing comes back from the channel: a restored
  wallet has no commitment to broadcast.

The wallet's own records under primary namespace `tender` (invoices, send
failures, splice-ins, sends on chain, activity history and checkpoint metadata,
spec 04) hold no keys or custody material. A restored wallet starts with an
empty `tender` namespace and loses that history, while existing balances follow
the seed-only rules above.

Activity history (`tender / activity` and `tender / activity_meta`) cannot be
rebuilt from the mnemonic and chain alone. A seed-only restore begins with an
empty feed and records a new opening baseline on its first settled snapshot,
while keeping the store preserves the feed and checkpoint.

Losing `tender / onchain_payments` does lose the client-`id` idempotency ledger
for sends on chain. The loss is detected at start if `tender` was wiped beside
LDK state (spec 04), and is undetectable after a full store wipe and seed-only
restore. Clients must not reuse prior `id`s after store loss without
independent confirmation, since absence on chain cannot exclude a signed or
in-flight payment (spec 03, Failure modes).

### Recovering force-closed channels from the seed

`Wallet::recover_static_remote_outputs`, `POST /recover` and `tender recover`
(spec 01) look for the `to_remote` outputs of channels the LSP has
force-closed and sweep them into the on-chain wallet. They need no channel
state. A channel still open has no such output.

- **Only on request.** No start and no restore runs it. One call looks up
  2,000 scripts on the Esplora server, the P2WPKH and the keyed-anchor script
  of each of the 1000 keys, and can take ten minutes on a rate-limited server.
  Calls run one after another.
- **What is left alone.** The script of every channel monitor the node holds,
  and every output its output sweeper tracks. LDK sweeps those itself.
- **One confirmation.** An unconfirmed output is counted and its amount
  reported, and a later call sweeps it.
- **Fee.** Without a named rate the sweep pays the node's channel-funding
  estimate, and the whole call is refused, a dry run included, if the estimate
  is over the on-chain send limit (spec 03, Fee rate). A named rate is bid as
  it is, over the limit included, as for a send; `1 sat/vB` is raised to LDK's
  253 sat/kWu signing floor, and any rate below that floor is refused. An
  output worth less than the fee to spend it is left and counted.
- **Dry run.** Reports newly discovered outputs that would be swept alongside
  existing pending sweeps. Signs, writes and broadcasts nothing.
- **A sweep is stored before it is broadcast**, in the node's store (spec 00,
  External evidence). Until it confirms, each later call makes a best-effort
  rebroadcast (ignoring chain-source refusals such as already-in-mempool). A
  later call with a named rate that BIP 125 allows replaces it instead. A new
  sweep or replacement the chain source refuses is dropped from the record.
- **A stop.** A sweep goes on if its caller goes away. `Wallet::stop` waits for
  it as for the other writes it tracks, at most 10 s (spec 01, Processes).
- **Balance.** A broadcast sweep is a payment to the on-chain wallet and counts
  as one (spec 03).

## Failure modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| The data dir is lost, the mnemonic written down | A restore and a start bring back the node key and the on-chain wallet; the LSP force-closes the channel when the wallet connects | On-chain funds: the wallet's. The channel balance: the wallet's once the commitment confirms, and swept when the user runs a recovery. HTLCs pending at the loss: not the wallet's |
| The data dir is lost, the LSP broadcasts a revoked commitment that pays it more | Nothing the wallet can act on: the revocation secrets were in the store | The LSP's, for what the revoked state gave it. The bogus `channel_reestablish` tells the LSP the wallet lost its state, so this is trust the wallet places in it |
| A recovery before the LSP's commitment confirms | It reports the unconfirmed output and sweeps nothing; run it again after one block | The wallet's |
| A recovery cannot read the chain source, or does not finish in ten minutes | An error; nothing broadcast | Unaffected; run it again |
| The chain source gives no clear answer to a sweep's broadcast | An error naming the sweep; it is on record, and the next recovery sends it again | The wallet's: the sweep pays its own on-chain wallet, and unswept outputs stay on the seed's scripts |
| The chain source refuses a new sweep or replacement | An error naming the sweep, which is dropped from the record | The wallet's, unswept; run it again |
| A recovery's sweep does not confirm at its rate | Each recovery lists it as waiting; one with a higher named rate replaces it | The wallet's |
| A channel the node holds pays the same static key as a lost one, one chance in 1000 for each pair | The recovery does not find the lost channel's output while the monitor of the held channel is kept | The wallet's, unswept until that monitor is gone |
| The data dir is lost and the LSP never comes back | The on-chain funds return; the channel stays open on chain | On-chain funds: the wallet's. The channel balance: no one's, until the LSP's key or the lost state turns up |
| The mnemonic is lost, the data dir kept | Nothing until the data dir goes too; show-seed prints the phrase again | The wallet's |
| `mnemonic` is not a valid phrase | The start refuses, naming the file and what is wrong with it | Unaffected; the node does not start |
| The data dir holds LDK Node's raw `seed` | The start refuses, naming the file; the data dir must be moved aside | Unaffected; nothing moved |
| A start with no `mnemonic` | Refused, naming the file and `tenderd init` and `tenderd restore` | Unaffected; the node does not start |
| A start given a mnemonic other than the one the data dir's node was built with | The build refuses: LDK Node's `WalletSetupFailed`. LDK Node's log names both wallets' public descriptors | Unaffected; the node does not start |
| The data dir holds the node's store and no `mnemonic` | The start refuses as above; init and restore refuse the data dir as not empty | The wallet's, in the store, but out of reach: only a `mnemonic` file put back beside the store recovers all of it. A restore into a fresh data dir recovers only what a lost data dir does (Open questions) |
| A crash while init or restore writes the mnemonic | `mnemonic.tmp` is left and `mnemonic` is missing; the start refuses, and init or restore runs again over the temporary file | Nothing yet: the node had not been built |
| Init or restore into a data dir that holds anything else | Refused, naming the data dir | Unaffected; nothing written |
| Init with standard output that is not a terminal | The mnemonic is written and no word printed; the output names show-seed | Unaffected; the phrase is still unseen |
| A restore with a phrase that is not valid | Refused, naming what is wrong as a start does; nothing written | Unaffected |
| A hangup, interrupt, quit or terminate signal while restore reads the phrase | The terminal's echo comes back on, the rest of the line is discarded and nothing is written | Unaffected |
| A restore while the original wallet still runs | The LSP force-closes the channel when the restored node connects; the original sees its channel close | The wallet's: both hold the same keys, and the original's node sweeps what its channel state claims to its on-chain wallet, which the restored one also sees |
| Show-seed with standard output that is not a terminal | Refused before the file is read | Unaffected |
| Another user on the machine | Cannot read `mnemonic` or the data dir | Unaffected |
| `mnemonic`'s mode loosened, any group or other bit set | A start and show-seed refuse, naming the file and its mode, before the phrase is read. Mode 0400 lets the wallet start again; it does not undo what the loose mode let others read | At risk: anyone the mode let in may hold the phrase, and the user who cannot rule that out moves the funds to a new wallet |
| Someone with the user's login, or a copy of the data dir | Holds the mnemonic | Theirs to take: the file is protected only by its mode |

## Boundaries & constraints

This spec owns the mnemonic: making it, keeping it, restoring it and showing
it, and what a restore recovers. Key derivation is LDK Node's and LDK's, and
the wallet relies on it as External evidence records. The wallet relies on the
LSP to answer a `channel_reestablish` with zero commitment numbers as BOLT 2
asks, by force-closing and broadcasting its latest commitment.

The node's store is the wallet's channel state, kept in the data dir or in the
store the host passed in (spec 04). It has no other copy unless the host chooses
a remote store such as VSS. The backup that makes recovery whole for local
stores is in Open questions.

Init, restore and show-seed are commands of the daemon's binary, not of the
CLI. They read and write the data dir, which only the daemon's binary is given,
and the CLI is a client of the API alone (spec 01). None of them talks to a
running daemon. The library generates, writes, parses and reads the mnemonic
and checks the data dir, and its start reads the mnemonic for the daemon. The
daemon's binary adds only the terminal: the echo, the terminal check and the
numbered words. A mobile surface keeps the mnemonic in its platform's keystore
and passes it to the library. Its spec says how.

- The mnemonic never reaches a log, a panic message, a `Debug` or `Display`, an
  error, a command-line argument or the terminal, except through init and
  show-seed (AGENTS.md, "Secrets stay in"). Its type prints as redacted in
  `Debug` and has no `Display`. Errors name a file and a word's position.
- The mnemonic reaches LDK Node only as `NodeEntropy`, whose `Debug` and
  `Display` print `NODE ENTROPY` (External evidence).
- The full scan's stop gap is at least LDK Node's address pool, so no address
  that the node has handed out falls outside a restore's scan (External
  evidence).
- Erasing the wallet's copies of the phrase does not clear the seed from the
  process: `NodeEntropy` is `Copy`, and LDK keeps its seed inside its
  `KeysManager` (inference from their types). Memory is not a boundary that
  this spec draws.

## External evidence

### BIP 39

Checked 2026-11-23 at `0d1b892`.

- "From mnemonic to seed": the seed is PBKDF2-HMAC-SHA512 over the sentence
  with `"mnemonic"` + passphrase as salt, 64 bytes; "every passphrase generates
  a valid seed".
- Shortcomings: "it is not possible to represent an arbitrary BIP-0032 seed via
  a BIP-0039 sentence: the conversion is one-way only".

### bip39

Checked 2026-12-20 at `bip39` 3.0.0.

- `Error` carries the position of an unknown word and counts, never a word
  (`src/lib.rs:115-130`).
- `Mnemonic`'s `Debug` prints only its language (`src/lib.rs:803-809`), and its
  `Display` prints the phrase.
- With the `zeroize` feature enabled, `Mnemonic` derives `Zeroize` and
  `ZeroizeOnDrop` (`src/lib.rs:208`).
- `from_entropy_in` accepts 128 to 256 bits in multiples of 32
  (`src/lib.rs:362-404`), and `to_seed` normalises the passphrase before
  delegating to `to_seed_normalized`, which runs 2,048 PBKDF2-HMAC-SHA512
  rounds (`src/lib.rs:703-721`).

### BOLTs

Checked 2026-11-23 at `1914628`.

- BOLT 1, "Peer storage": the sender "MUST limit its `blob` to 65531 bytes" and
  "SHOULD pad the `blob` to ensure its length is always exactly 65531 bytes". A
  receiver that offered `option_provide_storage` and has an open channel with
  the sender "MUST store the message", and "MUST send `peer_storage_retrieval`
  again after reconnection".
- BOLT 2, "Message Retransmission": "if `next_commitment_number` is zero: MUST
  immediately fail the channel and broadcast any relevant latest commitment
  transaction".
- BOLT 2, "The `splice_init` Message" and "The `splice_ack` Message": each
  carries a `funding_pubkey` and no other basepoint.

### bdk_wallet

- `Bip84` (checked 2026-11-23): "Expands to `wpkh(key/84'/{0,1}'/0'/{0,1}/*)`",
  with the coin type selected by network (`src/descriptor/template.rs:389`).
- Descriptor mismatch (`bdk_wallet` 3.2.0, checked 2026-12-16): the `Display`
  impl for a descriptor mismatch load error writes both the loaded and the
  expected descriptor (`src/wallet/error.rs:103-112`).

### LDK Node

- Raw seed file (`681da29`, checked 2026-12-05): 64 bytes from `getrandom`,
  created `create_new` with mode 0400 (`read_or_generate_seed_file`,
  `src/io/utils.rs:64-100`, mode at line 91). `NodeEntropy::from_seed_path`
  maps every failure to `EntropyError::InvalidSeedFile`, dropping the cause
  (`src/entropy.rs:107-112`).
- `NodeEntropy` (`f6de704`, checked 2026-12-20):
  `NodeEntropy::from_bip39_mnemonic(mnemonic, passphrase)` takes
  `mnemonic.to_seed("")` when `passphrase` is `None` (`src/entropy.rs:74-80`),
  and `NodeEntropy::from_seed_bytes(seed_bytes)` builds `NodeEntropy` directly
  from `[u8; 64]` (`src/entropy.rs:58-60`). LDK Node re-exports `bip39`
  (`src/lib.rs:124` at `ef03aee`, `src/lib.rs:127` at `681da29`). `NodeEntropy`
  is `Copy` without `Zeroize`, and its `Debug` and `Display` write
  `NODE ENTROPY` (`src/entropy.rs:48-50`, 115-125).
- Master key and `KeysManager` (`681da29`, checked 2026-12-05): builds the
  master key with `Xpriv::new_master(config.network, &seed_bytes)` and the
  on-chain wallet from `Bip84(xprv, External)` and `Bip84(xprv, Internal)`
  (`src/builder.rs:1795-1807`). Seeds LDK's `KeysManager` with
  `xprv.private_key.secret_bytes()` (`src/builder.rs:2039-2041`), and sets
  `v2_remote_key_derivation` (`src/wallet/mod.rs:4740`).
- Persisted wallet mismatch (`c3eb0b6`, checked 2026-12-16): loads a persisted
  on-chain wallet with `BdkWallet::load()` given the descriptors from the
  node's entropy, logs the load error (`src/builder.rs:1902`), and fails the
  build with `BuildError::WalletSetupFailed` when they do not match the stored
  ones (`src/builder.rs:1876-1903`).
- Address pool and full scan (`ef03aee`, checked 2026-11-23; text re-read at
  `681da29`, 2026-12-05): pays channel destination and shutdown scripts to
  addresses from its on-chain wallet's pool (`get_destination_script`,
  `get_shutdown_scriptpubkey`, `src/wallet/mod.rs:4856`, 4865 at `7baa665`,
  checked 2026-12-14). Keeps 16 addresses revealed ahead of use, "where it
  cannot hide funds from a full scan's stop gap", and "After a restore from
  seed, the pool refills from the keychain's first indices before the initial
  full scan runs" (`ADDRESS_POOL_SIZE`, `src/config.rs:158-172`). The stop gap
  defaults to 20 (`DEFAULT_FULL_SCAN_STOP_GAP`, line 146) and may be set as
  low as 1 (`MIN_FULL_SCAN_STOP_GAP`, line 151;
  `EsploraSyncConfig::full_scan_stop_gap`, line 760). "If no `sync_config` is
  given, default values are used" (`set_chain_source_esplora`,
  `src/builder.rs:403-408`), and "If this is our first sync, do a full scan
  with the configured gap limit" (`src/chain/esplora.rs:148-153`).
- LSP reconnect (`ef03aee`, checked 2026-11-23; text re-read at `681da29`,
  2026-12-05): connects to each configured LSP at start
  (`connect_and_discover_lsp`, `src/lib.rs:879-890`).
- VSS store (`681da29`, checked 2026-12-05): `build_with_vss_store`
  (`src/builder.rs:838-866`, behind `storage-vss`) encrypts under a key from
  `m/877'` of the master key (`src/io/vss_store.rs:78`). Docs state: "VSS
  support is in **alpha** and is considered experimental. Using VSS (or any
  remote persistence) may cause LDK to panic if persistence failures are
  unrecoverable" (`src/builder.rs:833-835`).

### rust-lightning

- `KeysManager` derivation (`d94367cbb`, `wallet-0.3`, checked 2026-12-05):
  `KeysManager::new` derives the node secret at `m/0'`, inbound payment key at
  `m/5'`, peer storage key at `m/6'` and static payment key at `m/8'` from
  `Xpriv::new_master(Network::Testnet, seed)`, noting that "when we aren't
  serializing the key, network doesn't matter"
  (`lightning/src/sign/mod.rs:2030-2120`). A channel's keys id is the channel's
  index since start, the start time in seconds and nanoseconds, and the user
  channel id (`generate_channel_keys_id`, lines 2477-2491).
- Static remote keys (`d94367cbb`, checked 2026-12-05): with
  `v2_remote_key_derivation` (introduced in rust-lightning#4117, merged
  2025-10-10, for "new and spliced channels if a new `KeysManager::new`
  argument is set"), "the `script_pubkey`s which receive funds on-chain when
  our counterparty force-closes will be one of a static set of
  [`STATIC_PAYMENT_KEY_COUNT`]*2 possible `script_pubkey`s"
  (`lightning/src/sign/mod.rs:2024-2027`). The count is 1000 (line 161), and
  the key is `m/8'/i'` for `i` the first 8 bytes of the channel's commitment
  seed modulo 1000 (`derive_payment_key_v2`, lines 2173-2182; index at lines
  2229-2230). `InMemorySigner::pubkeys` picks the payment key by the flag alone
  (`lightning/src/sign/mod.rs:1575-1578`), and LDK Node sets the flag, so every
  channel uses the v2 key from its open.
  `possible_v2_counterparty_closed_balance_spks` lists the static remote key
  and keyed-anchor scripts for use "if you've lost all data except your seed"
  (lines 2140-2171). Signing through `sign_spendable_outputs_psbt` re-derives
  the signer from the channel keys id (lines 2254-2290), which only channel
  state holds.
- Commitment `to_remote` output (`d94367cbb`, checked 2026-12-05): pays to a
  keyed-anchor P2WSH only on `anchors_zero_fee_htlc_tx` channels, and to a
  P2WPKH of the payment point otherwise
  (`lightning/src/ln/chan_utils.rs:1911-1916`). Inference: a zero-fee
  commitment channel's `to_remote` is the static remote key P2WPKH script in
  the set above.
- Stored node key mismatch (`8653ce2e1`, checked 2026-12-16):
  `ChannelManager::read` returns `DecodeError::InvalidValue` ("Key that was
  generated does not match the existing key.") when the stored node key differs
  from the signer's (`lightning/src/ln/channelmanager.rs:21270-21279`).
- Unknown-channel reestablish (`d7a9806`, checked 2026-11-23; text re-read at
  `d94367cbb`, 2026-12-05): answers a `channel_reestablish` for an unknown
  channel with "bogus ChannelReestablish for unknown channel to force channel
  closure", its commitment numbers 0
  (`lightning/src/ln/channelmanager.rs:13626-13651`), and on receiving one
  closes the channel: "Peer sent an invalid channel_reestablish to force close
  in a non-standard way" (`lightning/src/ln/channel.rs:10860-10868`).
- Peer storage (`d7a9806` and `main` `c1ad32e7c` (2026-11-21), checked
  2026-11-23; text re-read at `d94367cbb`, 2026-12-05): offers
  `option_provide_storage` (`channelmanager.rs:18114`), stores a peer's blob
  only with a funded channel and only up to 1024 bytes
  (`MAX_PEER_STORAGE_SIZE`, lines 3296-3302; `internal_peer_storage`, lines
  12180-12212), persisted with the manager (TLV 19, line 18838).
  `ChainMonitor::send_peer_storage` (serialising whole channel monitors up to
  65531 bytes) is behind `#[cfg(peer_storage)]`
  (`lightning/src/chain/chainmonitor.rs:985-1066`, set only by
  `ci/ci-tests-cfg-flags.sh:10`). On retrieval LDK only panics if the copy is
  newer than its state (`channelmanager.rs:12099-12177`), pointing to a
  non-existent `FundRecoverer` (`lightning/src/ln/our_peer_storage.rs:161`).

### LDK Server

Checked 2026-11-23 at `d7e7a2e`.

- Sets nothing on peer storage (no `peer_storage` or `provide_storage`
  references). Inference: an LDK LSP stores no LDK client's monitors, and no
  LDK client sends them.

## Open questions

- **A copy of the channel state.** Recovery is whole only with the node's
  store. One candidate is LDK Node's VSS store: alpha, remote-only, on a server
  that sees ciphertext and its timing. A host that serves a stale version gets
  the wallet to broadcast a revoked state if the wallet force-closes, so the
  LSP should not host it. The other candidate is peer storage, once LDK sends
  it, stores more than 1 KiB and restores from it (External evidence). Spec 05
  settles VSS leasing and spec 06 documents the stateless rollback limit and
  opt-in `FreshnessCell`. Choosing between VSS and peer storage for mainnet
  backups waits on mainnet readiness.
- **Encryption at rest.** The mnemonic is to be encrypted at rest. The open
  part is where the key comes from for an unattended start: a passphrase typed
  at every start, or a credential that the service manager holds for the
  daemon. Show-seed and init keep their interface. Only how they read and write
  the file changes.
- **Restoring into a data dir that kept its store.** A user who lost the
  `mnemonic` file but kept the node's store recovers everything only by putting
  the file back. A restore that accepted such a data dir would have to check
  the phrase against the store's node key before writing it, which needs LDK
  Node to report the node key a store was written with. This stays open until
  LDK Node does.
- **The mnemonic file's owner and the data dir's mode.** A start refuses a
  mnemonic whose mode lets other users in. It does not refuse one that another
  user owns, or one in a data dir, or a `<data_dir>` above it, whose mode lets
  other users replace it. Init and restore leave the data dir 0700, and
  `<data_dir>` only if they create it. Local SQLite starts tighten
  `<data_dir>/<network>/` to 0700 (spec 04), while `<data_dir>` above it and
  file ownership remain unchecked. This is settled by checking the owner
  against the process's user and the data dir's mode, as for the file, if a
  case calls for it.
- **The mobile keystore.** Which platform store holds the mnemonic and how the
  library takes it. This is settled by the mobile surface's spec.
