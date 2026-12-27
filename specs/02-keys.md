# Spec 02: Keys, the Mnemonic and Recovery

## Motivation

Every key the wallet holds derives from one secret: the node's key, the
on-chain wallet's, every channel's. A user who keeps that secret keeps the
wallet's on-chain funds and the means to claim its side of the channel once
the LSP closes it. A user who keeps nothing else loses what only the
channel's state can claim. This spec says what the secret is, where it is
kept, how a user writes it down and restores from it, and what comes back
from it alone.

Phoenix sets the bar here as elsewhere (spec 00): twelve words the user
writes down once, shown when the wallet is created and on request after,
no passphrase to remember, and a wallet that, once created, starts without
asking for anything.

**Rejected: LDK Node's raw seed file.** LDK Node writes 64 random bytes on
first start. A BIP39 seed is the output of PBKDF2 over a mnemonic, so 64
arbitrary bytes have no mnemonic (Evidence): the seed could only ever be
shown as hex, which no user copies by hand without error.

**Rejected: generating the mnemonic on the first start.** A daemon started
by a service manager has no one watching, so the wallet would hold funds
under a phrase nobody has seen. A wallet is created or restored first, as
other wallets do, and only then started.

**Rejected for now: the mnemonic encrypted at rest.** The daemon starts
unattended, from a service manager after a reboot, and a passphrase needs
either a person at every start or a credential stored somewhere the daemon
can read it. Encryption at rest is wanted; how it meets an unattended start
is an Open Question.

**Rejected: the OS keyring.** On Linux the keyring is the Secret Service
over the session's D-Bus, unlocked by a login; a daemon a service manager
starts at boot has no session to ask. On a phone the platform's keystore is
where the mnemonic belongs, and that surface's spec chooses it.

**Rejected: a BIP39 passphrase.** It costs the unattended start what
encryption does, and BIP39 makes every passphrase yield a valid wallet
(Evidence), so a mistyped one at restore shows an empty wallet and no
error.

**Rejected: one mnemonic for every network.** LDK Server keeps one seed
beside its networks' directories (spec 01, Evidence). The node key does not
depend on the network (What the mnemonic determines), so one mnemonic would
give a wallet the same node ID on every network, and a test wallet's file
would be the one a mainnet wallet spends from. A mnemonic per network keeps
each network's keys apart, and a test network's file is never a mainnet
seed (AGENTS.md, Networks).

**Rejected: show-seed through the API.** The API never returns key material
(spec 01, Boundaries), and every client that can open the socket would be
one that can read the seed.

**Rejected: peer storage with the LSP, for now.** BOLT 1's
`option_provide_storage` would have the LSP keep an encrypted copy of the
wallet's channel state and hand it back on reconnect. In LDK 0.3 the sending
side is compiled only under a `peer_storage` cfg its CI sets, the storing
side accepts 1 KiB where BOLT 1 lets a peer send 65531 bytes, and nothing
reads a channel back from a retrieved copy (Evidence). It needs three LDK
changes before it backs anything up.

**Rejected: a static channel backup.** An SCB records the peer, the funding
outpoint and the channel's keys id, so a restored node can ask the peer to
force-close and sign for its output. The wallet has one peer, named in its
configuration, and the output's key is one of a fixed set from the seed
(Evidence). What the seed lacks is the keys id LDK signs with today, which
an API that signs by the static key's index makes unneeded (Open
Questions). An SCB would be a second backup the user keeps current at every
channel open, for what that API gives from the seed alone.

## Behavior

### The mnemonic

- The wallet's secret is a BIP39 mnemonic from the English word list, with
  no BIP39 passphrase. The wallet generates 12 words; a restore takes any
  valid phrase of 12 to 24 words, so a phrase from another wallet keeps its
  length. The node's entropy is its 64-byte BIP39 seed (derived lazily once
  per `Mnemonic`, cached in boxed zeroized storage so moving a `Mnemonic`
  never copies the seed bytes, and handed to LDK Node via
  `NodeEntropy::from_seed_bytes`, matching `NodeEntropy::from_bip39_mnemonic`
  with no passphrase; Evidence), and every key below derives from it.
- The mnemonic lives in the network's directory of the data dir (spec 01,
  The data dir) as the file `mnemonic`: the phrase and a newline, mode
  0400, in a directory that init and restore leave 0700. Each network has
  its own. Below, "the data dir" is the network's directory,
  `<data_dir>/<network>/`.
- The library's start takes the mnemonic as a value, or reads `mnemonic`
  in the data dir itself for a host that keeps it there. A host builds one
  from a phrase or directly from raw BIP39 entropy (16, 20, 24, 28 or 32
  bytes) without passing through a phrase string, and the mnemonic and
  temporary phrase buffers are zeroized on drop. The daemon uses the second.
  It reads `mnemonic` before the wallet takes the store's lock (spec 04) or
  remote lease (spec 05) or opens its records, so a file that read refuses
  leaves the data dir as it was. Under the local lock it reads it again,
  through the locked canonical path (spec 04, Local single-instance lock),
  and builds the node from that read, so a link or working directory moved
  in between cannot put one directory's mnemonic over another's store. A
  file whose mode lets other users read or write it, any group or other bit
  set, refuses the start before its phrase is read, naming the file and its
  mode. The mode is that of the file opened, so the check and the read are
  of one file. The check is of the mode alone: not of the file's owner, nor
  of the data dir's mode (Open Questions). A file that is not a valid phrase
  refuses the start, naming the file and what is wrong: the position of a
  word not in the list, a word count other than 12 to 24 in threes, or a
  checksum that does not match. It never names a word.
- A start refuses, naming the file:
  - a data dir holding LDK Node's raw `seed` file, which has no mnemonic;
  - a data dir with no `mnemonic`, naming `tenderd init` and
    `tenderd restore`. A start never makes one.
- Nothing but init and restore writes `mnemonic`, and neither replaces one.
- Once a node has been built in the data dir, a start given another
  mnemonic is refused at the build, before the node starts: LDK Node loads
  its on-chain wallet only with the descriptors it was made with, and LDK
  its channel state only with the node key it was written under
  (Evidence).

### Creating a wallet: init and restore

- `tenderd init` generates a 12-word mnemonic from the operating system's
  randomness; `tenderd restore` reads a phrase from standard input: one
  line with echo off when standard input is a terminal, discarding what
  is pending there as echo goes off and comes back on, and up to 1 KiB
  otherwise. Each takes `--network` and `--data-dir` as the daemon does,
  acts on that network's directory alone, names the network in what it
  prints, and does not start the node.
- Each refuses, naming the data dir, unless the data dir is missing or
  holds nothing but the wallet's lock file and `mnemonic.tmp`, and holds
  the lock while it writes. A data dir with a node store and no `mnemonic`
  is refused with the rest: a new mnemonic would not match its channels.
- Each creates the data dir 0700, and `<data_dir>` 0700 with it if
  missing, or sets an existing data dir 0700, removes a `mnemonic.tmp` an earlier run left,
  writes the mnemonic to a new `mnemonic.tmp`, syncs it, renames it to
  `mnemonic` and syncs the directory. A start never reads a partial file.
- Init then prints the words, numbered, if standard output is a terminal,
  as show-seed does. Otherwise it prints no word and names show-seed. The
  words are printed only once they are on disk.
- The first start after a restore runs the node on the restored mnemonic.
  LDK Node's first sync of a node with no sync behind it is a full scan of
  the on-chain wallet (Evidence).

### Show-seed

- `tenderd show-seed` takes `--network` and `--data-dir` as the daemon
  does, names the network, and prints the words of that network's mnemonic,
  numbered, to standard output. It refuses before it reads
  the file unless standard output is a terminal, and refuses a file open to
  other users as a start does.
- It reads the file without the data dir's lock, whether or not a daemon
  runs on the data dir: reading changes nothing a running node depends on.
- The file's mode keeps every other user out, and the check above holds it
  to that; the terminal check keeps the phrase out of pipes, files and the
  output of a process that captures it.

### What the mnemonic determines

LDK Node turns the BIP39 seed into a BIP32 master key for the configured
network (Evidence):

| Key | Derived from | Recovered from the mnemonic alone |
|---|---|---|
| The on-chain wallet | BIP84, `m/84'/coin'/0'/{0,1}/*` of the master key | Yes, by scanning the chain |
| The node key | `m/0'` of LDK's `KeysManager`, seeded with the master key's private key | Yes |
| The payment key of each channel's `to_remote` output | One of 1000 keys at `m/8'/i'` of the `KeysManager` | The set, yes; which channel used which, no |
| The other channel keys (funding, revocation, delayed payment, HTLC) | The `KeysManager`'s channel key and a per-channel id from the clock at the node's start | No |
| The inbound payment key, the peer storage key | `m/5'` and `m/6'` of the `KeysManager` | Yes |

The node key does not depend on the network; the on-chain wallet's coin type
does (`0'` on mainnet, `1'` on the test networks). A BIP84 wallet elsewhere
restored from the same mnemonic sees the on-chain funds (inference: both
follow BIP39 and BIP84); no other implementation derives the Lightning keys.

### Recovery from the mnemonic alone

What a restored wallet gets back, by what the channel was doing when the
state was lost:

- **On-chain funds.** Every output to the on-chain wallet, including the
  outputs of a cooperative close and the sweeps of a force-close that
  happened before the loss: LDK Node pays both to addresses of its on-chain
  wallet, and keeps revealed addresses within its full scan's stop gap,
  which the wallet leaves at LDK Node's default (Evidence).
- **An open channel, the LSP reachable.** The restored node connects to the
  LSP at start and has no channel. The LSP sends `channel_reestablish` for
  the channel it has; LDK answers a reestablish for a channel it does not
  know with one whose commitment numbers are 0, and BOLT 2 has the LSP fail
  the channel and broadcast its latest commitment (Evidence). The wallet's
  balance in that commitment pays the `to_remote` output, a P2WPKH to one of
  the 1000 static payment keys. The restored node does not watch those
  scripts, so recovering the balance needs a scan and a sweep it does not
  have (Open Questions). This is inference from the code; it is not yet
  run on the harness.
- **HTLCs pending at the loss.** Claiming an HTLC output needs the
  channel's HTLC key, which the mnemonic does not give: the wallet cannot
  claim one. An incoming HTLC returns to the LSP at its expiry (inference).
- **A cooperative close after the loss.** None: it needs the wallet's
  signature with the channel's funding key, which the mnemonic does not
  give. The only close is the LSP's force-close above.
- **A splice in flight.** A splice changes only the funding key: neither
  `splice_init` nor `splice_ack` carries a payment basepoint (BOLT 2), so
  the `to_remote` key is the channel's from its open. The LSP's latest
  commitment spends the splice's output and confirms only after the splice
  does (spec 00, Failure Modes); the balance then pays the same static
  script.
- **The LSP gone for good.** Nothing comes back from the channel: a
  restored wallet has no commitment to broadcast.

The wallet's own records under primary namespace `tender` (invoices, send
failures, splice-ins, sends on chain, activity history and checkpoint metadata,
spec 04) hold no keys or custody material: a restored wallet starts with an
empty `tender` namespace and loses that history, while existing balances follow
the seed-only rules above. Activity history (`tender / activity` and
`tender / activity_meta`) cannot be rebuilt from the mnemonic and chain alone;
a seed-only restore begins with an empty feed and records a new opening
baseline on its first settled snapshot, while keeping the store preserves the
feed and checkpoint. Losing `tender / onchain_payments` does lose the client-`id` idempotency
ledger for sends on chain (detected at start if `tender` was wiped beside
LDK state, spec 04; undetectable after a full store wipe and seed-only
restore): clients must not reuse prior `id`s after store loss without
independent confirmation, since absence on chain cannot exclude a signed or
in-flight payment (spec 03, Failure Modes). A record the wallet comes to keep that it cannot rebuild
from the seed and the chain names its backup in its spec (AGENTS.md,
"Recoverable from the seed").

## Boundaries

This spec owns the mnemonic: making it, keeping it, restoring it and
showing it, and what a restore recovers. Key derivation is LDK Node's and
LDK's, and the wallet relies on it as the Evidence reads it. The wallet
relies on the LSP to answer a `channel_reestablish` with zero commitment
numbers as BOLT 2 asks, by force-closing and broadcasting its latest
commitment.

The node's store is the wallet's channel state, kept in the data dir or in
the store the host passed in (spec 04). It has no other copy unless the host
chooses a remote store such as VSS: the backup that makes recovery whole for
local stores is an Open Question.

Init, restore and show-seed are commands of the daemon's binary, not of
the CLI: they read and write the data dir, which only the daemon's binary
is given, and the CLI is a client of the API alone (spec 01). None talks to
a running daemon. The library generates, writes, parses and reads the
mnemonic and checks the data dir, and its start reads the mnemonic for the
daemon; the daemon's binary adds only the terminal: the echo, the terminal
check and the numbered words. A mobile surface keeps the mnemonic in its
platform's keystore and passes it to the library; its spec says how.

## Failure Modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| The data dir is lost, the mnemonic written down | A restore and a start bring back the node key and the on-chain wallet; the LSP force-closes the channel when the wallet connects | On-chain funds: the wallet's. The channel balance: the wallet's once the commitment confirms, but unswept until the wallet can scan for its `to_remote` output (Open Questions). HTLCs pending at the loss: not the wallet's |
| The data dir is lost, the LSP broadcasts a revoked commitment that pays it more | Nothing the wallet can act on: the revocation secrets were in the store | The LSP's, for what the revoked state gave it. The bogus `channel_reestablish` tells the LSP the wallet lost its state, so this is trust the wallet places in it |
| The data dir is lost and the LSP never comes back | The on-chain funds return; the channel stays open on chain | On-chain funds: the wallet's. The channel balance: no one's, until the LSP's key or the lost state turns up |
| The mnemonic is lost, the data dir kept | Nothing until the data dir goes too; show-seed prints the phrase again | The wallet's |
| `mnemonic` is not a valid phrase | The start refuses, naming the file and what is wrong with it | Unaffected; the node does not start |
| The data dir holds LDK Node's raw `seed` | The start refuses, naming the file; the data dir must be moved aside | Unaffected; nothing moved |
| A start with no `mnemonic` | Refused, naming the file and `tenderd init` and `tenderd restore` | Unaffected; the node does not start |
| A start given a mnemonic other than the one the data dir's node was built with | The build refuses: LDK Node's `WalletSetupFailed`. LDK Node's log names both wallets' public descriptors | Unaffected; the node does not start |
| The data dir holds the node's store and no `mnemonic` | The start refuses as above; init and restore refuse the data dir as not empty | The wallet's, in the store, but out of reach: only a `mnemonic` file put back beside the store recovers all of it. A restore into a fresh data dir recovers only what a lost data dir does (Open Questions) |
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

## Constraints

- The mnemonic never reaches a log, a panic message, a `Debug` or
  `Display`, an error, a command-line argument or the terminal, except
  through init and show-seed (AGENTS.md, "Secrets stay in"). Its type prints as
  redacted in `Debug` and has no `Display`; errors name a file and a word's
  position. Each holds by a test named after it.
- The mnemonic reaches LDK Node only as `NodeEntropy`, whose `Debug` and
  `Display` print `NODE ENTROPY` (Evidence).
- The full scan's stop gap is at least LDK Node's address pool, so no
  address the node has handed out falls outside a restore's scan (Evidence).
- Erasing the wallet's copies of the phrase does not clear the seed from
  the process: `NodeEntropy` is `Copy`, and LDK keeps its seed inside its
  `KeysManager` (inference from their types). Memory is not a boundary this
  spec draws.

## Evidence

Read on 2026-11-23, at LDK Node `ef03aee` (upstream main `0fc5565` plus
one commit, which changes `src/event.rs` and moves `src/lib.rs` after its
line 140 down by two), LDK
`d7a9806` (`v0.3-rc3`, which it pins) unless another revision is named, BOLTs `1914628`, BIP 39 `0d1b892` and
`bdk_wallet` 3.2.0, which the wallet's `Cargo.lock` resolves. The text
cited reads the same at the wallet's pin, LDK Node `681da29` on LDK
`d94367cbb` (`wallet-0.3`, read 2026-12-05; spec 00, Evidence).

- LDK Node's seed file is 64 bytes from `getrandom`, created `create_new`
  with mode 0400 (`read_or_generate_seed_file`, `src/io/utils.rs:64-100`,
  the mode at 91). `NodeEntropy::from_seed_path` maps
  every failure to `EntropyError::InvalidSeedFile`, dropping the cause
  (`src/entropy.rs:107-112`).
- LDK Node loads a persisted on-chain wallet with `BdkWallet::load()`
  given the descriptors from the node's entropy, and fails the build with
  `BuildError::WalletSetupFailed` when they do not match the stored ones
  (LDK Node `c3eb0b6`, `src/builder.rs:1876-1903`). LDK's
  `ChannelManager::read` returns `DecodeError::InvalidValue` when the
  stored node key differs from the signer's: "Key that was generated does
  not match the existing key." (rust-lightning `8653ce2e1`,
  `lightning/src/ln/channelmanager.rs:21270-21279`). The test
  `a_node_built_from_one_mnemonic_refuses_another` builds a node from one
  mnemonic, then from another, and sees `WalletSetupFailed`. LDK Node logs
  the load error (`src/builder.rs:1902`), whose `Display` for a descriptor
  mismatch writes the loaded and the expected descriptor (bdk_wallet 3.2.0,
  `src/wallet/error.rs:103-112`). Read 2026-12-16.
- `NodeEntropy::from_bip39_mnemonic(mnemonic, passphrase)` takes the BIP39
  seed (`mnemonic.to_seed("")` when `passphrase` is `None`; LDK Node `f6de704`,
  `src/entropy.rs:74-80`), and `NodeEntropy::from_seed_bytes(seed_bytes)`
  builds `NodeEntropy` directly from `[u8; 64]` (`src/entropy.rs:58-60`,
  read 2026-12-20). LDK Node re-exports `bip39` (`src/lib.rs:124`).
  `NodeEntropy` is `Copy` without `Zeroize`, and its `Debug` and `Display`
  write `NODE ENTROPY` (`src/entropy.rs:48-50`, 115-125).
- BIP 39, "From mnemonic to seed": the seed is PBKDF2-HMAC-SHA512 over the
  sentence with "mnemonic" + passphrase as salt, 64 bytes; "every passphrase
  generates a valid seed". Under its shortcomings: "it is not possible to
  represent an arbitrary BIP-0032 seed via a BIP-0039 sentence: the
  conversion is one-way only".
- bip39 3.0.0, which LDK Node resolves: `Error` carries the position of an
  unknown word and counts, never a word (`src/lib.rs:115-130`); `Mnemonic`'s
  `Debug` prints only its language (803-809), and its `Display` prints the
  phrase. With its `zeroize` feature enabled, `Mnemonic` derives `Zeroize`
  and `ZeroizeOnDrop` (`src/lib.rs:208`), `from_entropy_in` accepts 128
  to 256 bits in multiples of 32 (`src/lib.rs:362-404`), and `to_seed`
  normalizes the passphrase before delegating to `to_seed_normalized`,
  which runs 2,048 PBKDF2-HMAC-SHA512 rounds (`src/lib.rs:703-721`; read
  2026-12-20).
- LDK Node builds the master key with `Xpriv::new_master(config.network,
  &seed_bytes)` and the on-chain wallet from `Bip84(xprv, External)` and
  `Bip84(xprv, Internal)` (`src/builder.rs:1795-1807`). `bdk_wallet` 3.2.0's `Bip84` "Expands to
  `wpkh(key/84'/{0,1}'/0'/{0,1}/*)`", the coin type by network
  (`src/descriptor/template.rs:389`).
- LDK Node seeds LDK's `KeysManager` with the master key's private key,
  `xprv.private_key.secret_bytes()` (`src/builder.rs:2039-2041`), and sets `v2_remote_key_derivation`
  (`src/wallet/mod.rs:4740`).
- `KeysManager::new` derives the node secret at `m/0'`, the inbound payment
  key at `m/5'`, the peer storage key at `m/6'` and the static payment key
  at `m/8'`, from `Xpriv::new_master(Network::Testnet, seed)`, noting that
  "when we aren't serializing the key, network doesn't matter"
  (`lightning/src/sign/mod.rs:2030-2120`). A channel's keys id is the
  channel's index since start, the start time in seconds and nanoseconds,
  and the user channel id (`generate_channel_keys_id`, 2477-2491).
- With `v2_remote_key_derivation`, "the `script_pubkey`s which receive funds
  on-chain when our counterparty force-closes will be one of a static set of
  [`STATIC_PAYMENT_KEY_COUNT`]*2 possible `script_pubkey`s"
  (`lightning/src/sign/mod.rs:2024-2027`); the count is 1000 (161); the key
  is `m/8'/i'` for `i` the first 8 bytes of the channel's commitment seed
  modulo 1000 (`derive_payment_key_v2`, 2173-2182; the index at 2229-2230).
  `possible_v2_counterparty_closed_balance_spks` lists the static
  remote key and keyed-anchor scripts for each key, for use "if you've lost
  all data except your seed" (2140-2171). Signing for one through
  `sign_spendable_outputs_psbt` re-derives the signer from the output's
  channel keys id (2254-2290), which only the channel's state holds. The
  derivation came in rust-lightning#4117 (merged 2025-10-10), whose message
  says it is used "for new and spliced channels if a new `KeysManager::new`
  argument is set".
- The KeysManager's docs say spliced channels use the v2 key even without
  the flag (`lightning/src/sign/mod.rs:153-156`), but `InMemorySigner::pubkeys`
  chooses the payment key by the flag alone (1575-1578), and #4117 changes
  nothing in `lightning/src/ln/channel.rs`. Unresolved, and moot for this
  wallet: LDK Node sets the flag, so every channel uses the v2 key from its
  open.
- A commitment pays the counterparty's balance to a keyed-anchor P2WSH only
  on `anchors_zero_fee_htlc_tx` channels, and to a P2WPKH of the payment
  point otherwise (`lightning/src/ln/chan_utils.rs:1905-1910`). Inference:
  a zero-fee commitment channel's `to_remote` is the static remote key
  script in the list above.
- BOLT 2, "The `splice_init` Message" and "The `splice_ack` Message": each
  carries a `funding_pubkey` and no other basepoint.
- LDK Node pays a channel's destination and shutdown scripts to addresses
  from its on-chain wallet's pool (`get_destination_script`,
  `get_shutdown_scriptpubkey`, `src/wallet/mod.rs:4856`, 4865 at
  `7baa665`, read 2026-12-14). It keeps 16 addresses revealed ahead of use, "where it cannot
  hide funds from a full scan's stop gap", and "After a restore from seed,
  the pool refills from the keychain's first indices before the initial
  full scan runs" (`ADDRESS_POOL_SIZE`, `src/config.rs:158-172`). The stop
  gap defaults to 20 (`DEFAULT_FULL_SCAN_STOP_GAP`, 146), and may be set as
  low as 1 (`MIN_FULL_SCAN_STOP_GAP`, 151;
  `EsploraSyncConfig::full_scan_stop_gap`, 760). "If no `sync_config` is
  given, default values are used" (`set_chain_source_esplora`,
  `src/builder.rs:403-408`), and the wallet gives none to its chain source
  (`crates/node/src/lib.rs`, `started`). "If this is our first sync, do a
  full scan with the configured gap limit" (`src/chain/esplora.rs:148-153`).
- LDK Node connects to each configured LSP at start
  (`connect_and_discover_lsp`, `src/lib.rs:879-890`).
- LDK answers a `channel_reestablish` for a channel it does not know with
  "bogus ChannelReestablish for unknown channel to force channel closure",
  its commitment numbers 0 (`lightning/src/ln/channelmanager.rs:13626-13651`).
  A node receiving one closes the channel: "Peer sent an invalid
  channel_reestablish to force close in a non-standard way"
  (`lightning/src/ln/channel.rs:10860-10868`). BOLT 2, "Message
  Retransmission": "if `next_commitment_number` is zero: MUST immediately
  fail the channel and broadcast any relevant latest commitment
  transaction".
- BOLT 1, "Peer storage": the sender "MUST limit its `blob` to 65531 bytes"
  and "SHOULD pad the `blob` to ensure its length is always exactly 65531
  bytes"; a receiver that offered `option_provide_storage` and has an open
  channel with the sender "MUST store the message", and "MUST send
  `peer_storage_retrieval` again after reconnection".
- LDK offers `option_provide_storage` (`provided_init_features`,
  `lightning/src/ln/channelmanager.rs:18114`), stores a peer's blob only
  with a funded channel and only up to 1024 bytes
  (`MAX_PEER_STORAGE_SIZE`, 3296-3302; `internal_peer_storage`,
  12180-12212), and persists it with the manager (TLV 19, 18838). The
  sending side, `ChainMonitor::send_peer_storage`, which serializes whole
  channel monitors up to 65531 bytes, is under `#[cfg(peer_storage)]`
  (`lightning/src/chain/chainmonitor.rs:985-1066`), a cfg set only by
  `ci/ci-tests-cfg-flags.sh:10`. On retrieval LDK only panics if the copy is
  newer than its state, telling the user to "Use the FundRecoverer"
  (`channelmanager.rs:12099-12177`), which does not exist: "TODO(aditya):
  Write FundRecoverer to use `monitor_bytes` to drop onchain"
  (`lightning/src/ln/our_peer_storage.rs:161`). All three hold on
  rust-lightning main `c1ad32e7c` (2026-11-21). LDK Server `d7e7a2e` sets
  nothing on peer storage (no `peer_storage` or `provide_storage` in it).
  Inference: an LDK LSP stores no LDK client's monitors, and no LDK client
  sends them.
- LDK Node can keep its whole store on a VSS server
  (`build_with_vss_store`, `src/builder.rs:838-866`, behind the
  `storage-vss` feature), encrypted under a key from `m/877'` of the master
  key (`src/io/vss_store.rs:78`). Its docs: "VSS support is
  in **alpha** and is considered experimental. Using VSS (or any remote
  persistence) may cause LDK to panic if persistence failures are
  unrecoverable" (`src/builder.rs:833-835`).

## Open Questions

- **Sweeping the `to_remote` output after a restore.** LDK lists the
  scripts but signs for one only with the channel's keys id, which the
  state held, and LDK Node neither watches the scripts nor exposes the
  `KeysManager` (Evidence). Settled by an LDK API that signs for a static
  payment script by its index, upstream, and an LDK Node call that scans
  for the 2000 scripts and sweeps what it finds to the on-chain wallet.
  Re-deriving `m/8'/i'` in the wallet would copy LDK's private derivation,
  and is rejected.
- **A copy of the channel state.** Recovery is whole only with the node's
  store. Candidates: LDK Node's VSS store, alpha, remote-only, on a server
  that sees ciphertext and its timing; a host that serves a stale version
  gets the wallet to broadcast a revoked state if it force-closes, so the
  LSP should not host it. Or peer storage, once LDK sends it, stores more
  than 1 KiB and restores from it (Evidence). Spec 05 settles VSS leasing
  and spec 06 documents the stateless rollback limit and opt-in
  `FreshnessCell`; choosing between VSS and peer storage for mainnet backups
  waits on mainnet readiness.
- **The restored wallet's force-close on the harness.** The chain from a
  restore to the LSP's force-close and a `to_remote` output at a static
  script is read from code, not run. Settled by an e2e scenario that
  restores a funded wallet into an empty data dir.
- **Encryption at rest.** The mnemonic is to be encrypted at rest. Open is
  where the key comes from for an unattended start: a passphrase typed at
  every start, or a credential the service manager holds for the daemon.
  Show-seed and init keep their interface; only how they read and write
  the file changes.
- **Restoring into a data dir that kept its store.** A user who lost the
  `mnemonic` file but kept the node's store recovers everything only by
  putting the file back. A restore that accepted such a data dir would have
  to check the phrase against the store's node key before writing it, which
  needs LDK Node to report the node key a store was written with. Open
  until it does.
- **The mnemonic file's owner and the data dir's mode.** A start refuses a
  mnemonic whose mode lets other users in, but not one another user owns,
  nor one in a data dir, or a `<data_dir>` above it, whose mode lets other
  users replace it. Init and restore leave the data dir 0700, and
  `<data_dir>` only if they create it; local SQLite starts tighten
  `<data_dir>/<network>/` to 0700 (spec 04), while `<data_dir>` above it
  and file ownership remain unchecked.
  Settled by checking the owner against the process's user and the data
  dir's mode, as for the file, if a case calls for it.
- **The mobile keystore.** Which platform store holds the mnemonic and how
  the library takes it. Settled by the mobile surface's spec.
