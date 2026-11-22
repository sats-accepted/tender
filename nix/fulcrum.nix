# nixpkgs' Fulcrum 1.12 recipe, built at 2.x with a newer RocksDB.
{ pkgs }:
(pkgs.fulcrum.override { rocksdb_7_10 = pkgs.rocksdb; }).overrideAttrs (
  finalAttrs: _: {
    version = "2.1.4";
    src = pkgs.fetchFromGitHub {
      owner = "cculianu";
      repo = "Fulcrum";
      tag = "v${finalAttrs.version}";
      hash = "sha256-YfID94tmNTg+BqEEAmB3if+gNCNrU3NamTOMVfjXAMY=";
    };
  }
)
