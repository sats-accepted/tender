{
  description = "Tender: self-custodial Lightning for merchants, a client of an LSP";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
    flake-utils.url = "github:numtide/flake-utils";
    # Spec 00, Boundaries & constraints: pre-release, pinned to the commit its External evidence was
    # read at.
    # Upstream d7e7a2e plus commits that build it against our LDK Node wallet-0.3 fork and
    # expose its LSPS2 existing_client_buys, contribute_only_to_own_splices and inbound splice
    # depth settings.
    ldk-server = {
      url = "github:amackillop/ldk-server/3c4a6569dd5fb0504f607525ecb0805e08a4e168";
      flake = false;
    };
    # Spec 00, External evidence: the harness's snapshot server, at the commit its External evidence
    # was read at.
    rapid-gossip-sync-server = {
      url = "github:lightningdevkit/rapid-gossip-sync-server/3980d6e97a1e9de25f11b5acd2e6b6d073a1981a";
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
      rapid-gossip-sync-server,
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
          cargoVendorDir = craneLib.vendorCargoDeps {
            src = ldk-server;
            # A new rev is a new key: add its hash, or crane warns and fetches it at eval time.
            outputHashes = {
              "git+https://github.com/amackillop/ldk-node?rev=8902f239a85e0d76fd16dc2541c4e7e07d638da2#8902f239a85e0d76fd16dc2541c4e7e07d638da2" =
                "sha256-6RHsf1DxG/XvG9pWSBq4ruXKXqE/XoMOUJUGMmQfNsk=";
              "git+https://github.com/amackillop/rust-lightning?rev=8653ce2e17a32b679326e2e181c2318968190385#8653ce2e17a32b679326e2e181c2318968190385" =
                "sha256-Iq5tMD6wTTOX1kZ3CK0wWnA3WLrMOsq3vjapXdX69NA=";
              "git+https://github.com/benthecarman/bitcoin-payment-instructions?rev=b787f0baf7e8c82a64b578eb81bf358a40b731f8#b787f0baf7e8c82a64b578eb81bf358a40b731f8" =
                "sha256-NBkCTwfBCqwU/Bkvd/SXxXPfa7HDXYVZaYX1GaSCMhU=";
            };
          };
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
        # bkb's MCP server, for AGENTS.md's protocol-fact rule.
        bkbMcp = craneLib.buildPackage {
          src = pkgs.fetchCrate {
            pname = "bkb-mcp";
            version = "0.3.0";
            hash = "sha256-MVRCVIDOsx0uW1d8h0RGQpsCaKMsohIYxjWroX/uZY8=";
          };
          strictDeps = true;
          cargoExtraArgs = "--locked";
          # As for LDK Server: the hook fills the RUNPATH the linker leaves empty.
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
        # The snapshot server, for the regtest images.
        rgsServer = craneLib.buildPackage {
          pname = "rapid-gossip-sync-server";
          version = "0-unstable-${builtins.substring 0 8 rapid-gossip-sync-server.rev}";
          src = rapid-gossip-sync-server;
          strictDeps = true;
          cargoExtraArgs = "--locked";
          # Its tests need a PostgreSQL server.
          doCheck = false;
        };
        esplora = import ./nix/esplora.nix { inherit pkgs; };
        workspace = import ./nix/workspace.nix {
          inherit (pkgs)
            lib
            runCommand
            stdenv
            cargo-hakari
            nodejs
            typescript
            ;
          inherit craneLib;
        };
      in
      {
        packages =
          workspace.packages
          # Linux images of Linux binaries.
          // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
            regtest-images = import ./nix/regtest-images.nix { inherit pkgs ldkServer rgsServer; };
          };

        checks = workspace.checks // {
          # The git hooks: shellcheck, and the commit-msg tests.
          hooks =
            pkgs.runCommand "tender-hooks"
              {
                nativeBuildInputs = [ pkgs.shellcheck ];
                src = pkgs.lib.fileset.toSource {
                  root = ./.;
                  fileset = pkgs.lib.fileset.unions [
                    ./.githooks
                    ./nix/commit-msg-test.sh
                  ];
                };
              }
              ''
                cd $src
                shellcheck .githooks/* nix/commit-msg-test.sh
                bash nix/commit-msg-test.sh
                touch $out
              '';
          # The flake's Nix code: formatting and lints.
          nix =
            pkgs.runCommand "tender-nix-lint"
              {
                nativeBuildInputs = with pkgs; [
                  deadnix
                  nixfmt
                  statix
                ];
                src = pkgs.lib.fileset.toSource {
                  root = ./.;
                  fileset = pkgs.lib.fileset.fileFilter (f: f.hasExt "nix") ./.;
                };
              }
              ''
                cd $src
                mapfile -t files < <(find . -name '*.nix' | sort)
                nixfmt --check "''${files[@]}"
                for f in "''${files[@]}"; do statix check "$f"; done
                deadnix --fail "''${files[@]}"
                touch $out
              '';
        };

        devShells.default = pkgs.mkShell {
          packages = [
            toolchain
            bkbMcp
          ]
          ++ (with pkgs; [
            just
            rust-analyzer
            # Supply chain: advisories, sources, bans, licenses
            cargo-deny
            # One feature set per dependency, whichever crates a build selects
            cargo-hakari
            # Nix formatting and lints
            deadnix
            nixfmt
            statix
            # The git hooks
            shellcheck
            # The web page: tsc builds it, and Node runs its tests
            nodejs
            typescript
          ])
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            # Skip fsync in fork integration suites (run durability tests un-wrapped)
            pkgs.libeatmydata
          ];

          shellHook = ''
            echo "================================================================================"
            echo "Tender Development Environment"

            echo "Configuring Project..."
            git config core.hooksPath .githooks

            echo "Development Environment Ready."
            echo "================================================================================"
          ''
          + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            export LD_LIBRARY_PATH="${
              pkgs.lib.makeLibraryPath [
                pkgs.stdenv.cc.cc.lib
              ]
            }''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
          '';
        };

        # Shell for upstream fork worktrees.
        devShells.fork = pkgs.mkShell {
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [
            pkgs.openssl
            pkgs.stdenv.cc.cc.lib
          ];
          packages = [
            toolchain
            pkgs.bitcoind
            pkgs.cargo-nextest
            esplora
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.libeatmydata
          ];

          BITCOIND_EXE = pkgs.lib.getExe' pkgs.bitcoind "bitcoind";
          ELECTRS_EXE = pkgs.lib.getExe' esplora "electrs";

          shellHook = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            export LD_LIBRARY_PATH="${
              pkgs.lib.makeLibraryPath [
                pkgs.openssl
                pkgs.stdenv.cc.cc.lib
              ]
            }''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
          '';
        };
      }
    );
}
