{
  description = "Wallet: a self-custodial Lightning wallet, a client of an LSP";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
    flake-utils.url = "github:numtide/flake-utils";
    # Spec 00, Constraints: pre-release, pinned to the commit its Evidence was read at.
    ldk-server = {
      url = "github:lightningdevkit/ldk-server/d7e7a2e708664af922c53c786ad6a5df622f5dd8";
      flake = false;
    };
  };

  outputs =
    {
      nixpkgs,
      fenix,
      crane,
      flake-utils,
      ldk-server,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};

        toolchain = fenix.packages.${system}.stable.withComponents [
          "cargo"
          "clippy"
          "rust-src"
          "rustc"
          "rustfmt"
        ];

        craneLib = (crane.mkLib pkgs).overrideToolchain toolchain;

        # The LSP's daemon and its CLI, for the regtest images.
        ldkServer = craneLib.buildPackage {
          pname = "ldk-server";
          version = "0-unstable-${builtins.substring 0 8 ldk-server.rev}";
          src = ldk-server;
          strictDeps = true;
          cargoExtraArgs = "--locked -p ldk-server -p ldk-server-cli --features ldk-server/experimental-lsps2-support";
          # Its build scripts read the hash from git, which a store path lacks.
          GIT_HASH = ldk-server.rev;
          # The linker leaves RUNPATH empty; the hook fills it from buildInputs.
          nativeBuildInputs = [
            pkgs.pkg-config
            pkgs.autoPatchelfHook
          ];
          buildInputs = [
            pkgs.openssl
            pkgs.stdenv.cc.cc.lib
          ];
          doCheck = false;
        };
        workspace = import ./nix/workspace.nix {
          inherit (pkgs) lib runCommand cargo-hakari;
          inherit craneLib;
        };
      in
      {
        packages =
          workspace.packages
          # Linux images of Linux binaries.
          // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
            regtest-images = import ./nix/regtest-images.nix { inherit pkgs ldkServer; };
          };

        inherit (workspace) checks;

        devShells.default = pkgs.mkShell {
          packages = [
            toolchain
          ]
          ++ (with pkgs; [
            just
            rust-analyzer
            # Supply chain: advisories, sources, bans, licenses
            cargo-deny
            # One feature set per dependency, whichever crates a build selects
            cargo-hakari
            # Nix tooling
            nixfmt
            statix
            deadnix
          ]);

          shellHook = ''
            echo "================================================================================"
            echo "Wallet Development Environment"

            echo "Configuring Project..."
            git config core.hooksPath .githooks

            echo "Development Environment Ready."
            echo "================================================================================"
          '';
        };
      }
    );
}
