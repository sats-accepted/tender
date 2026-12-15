# nixpkgs' 503b740 aborts on a missing mempool edge at eviction (a warning since upstream's
# 919fed6bf), and linked against nixpkgs' RocksDB 10.10.1 it segfaulted at startup.
{ pkgs }:
pkgs.blockstream-electrs.overrideAttrs (old: rec {
  version = "0.4.1-unstable-2026-12-03";
  src = pkgs.fetchFromGitHub {
    owner = "Blockstream";
    repo = "electrs";
    rev = "a5e1bd6ed265a23e2be7a414ad9cc4d0fedab8d7";
    hash = "sha256-mID9NhZ0RaTZ8JIfIBuZ60HIxq3LqH8RQnv+hTE8rF4=";
  };
  cargoDeps = pkgs.rustPlatform.fetchCargoVendor {
    inherit src;
    name = "${old.pname}-${version}";
    hash = "sha256-+V08Z5dOSMvL/SdbH1nPm5C2dCTkJapgcKncmGAEXjI=";
  };
  env = removeAttrs old.env [
    "ROCKSDB_INCLUDE_DIR"
    "ROCKSDB_LIB_DIR"
  ];
  # Its REST tests timed out on bitcoind's RPC in local builds.
  doCheck = false;
})
