# Linked against nixpkgs' RocksDB 10.10.1 it segfaulted at startup; this builds the bundled one.
{ pkgs }:
pkgs.blockstream-electrs.overrideAttrs (old: {
  env = removeAttrs old.env [
    "ROCKSDB_INCLUDE_DIR"
    "ROCKSDB_LIB_DIR"
  ];
  # Its REST tests timed out on bitcoind's RPC in local builds; Hydra's pass.
  doCheck = false;
})
