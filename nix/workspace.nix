# The workspace's crates, each built in a derivation of its own and chained through
# cargoArtifacts, so an edit rebuilds only the edited crate and the crates above it.
{
  lib,
  runCommand,
  stdenv,
  craneLib,
  cargo-hakari,
  nodejs,
  typescript,
}:
let
  root = ../.;
  manifest = dir: lib.importTOML (root + "/${dir}/Cargo.toml");
  inherit (lib.importTOML (root + "/Cargo.toml")) workspace;
  inherit (workspace) members;
  inherit (workspace.package) version;
  pnameOf = dir: (manifest dir).package.name;

  memberAt =
    path:
    lib.findFirst (
      m: toString (root + "/${m}") == path
    ) (throw "${path} is not a workspace member") members;

  depKinds = [
    "build-dependencies"
    "dependencies"
    "dev-dependencies"
  ];
  # A member's dependency tables of the given kinds, target-specific ones included.
  tablesOf =
    kinds: dir:
    let
      m = manifest dir;
    in
    lib.concatMap (t: map (k: t.${k} or { }) kinds) ([ m ] ++ lib.attrValues (m.target or { }));
  pathEntries = lib.filterAttrs (_: dep: dep ? path);

  # The members a member names by path in the given dependency tables.
  pathDepsIn =
    kinds: dir:
    lib.unique (
      lib.concatMap (
        table:
        lib.mapAttrsToList (_: dep: memberAt (toString (root + "/${dir}/${dep.path}"))) (pathEntries table)
      ) (tablesOf kinds dir)
    );
  pathDeps = pathDepsIn [
    "build-dependencies"
    "dependencies"
  ];
  devDeps = pathDepsIn [ "dev-dependencies" ];
  # What a member's tests and lints build on: its dependencies and its dev-dependencies.
  allDeps = dir: lib.unique (pathDeps dir ++ devDeps dir);

  # Transitive path dependencies of `dirs`, dependencies before dependents.
  closure = dirs: lib.unique (lib.concatMap (d: closure (pathDeps d) ++ [ d ]) dirs);
  dependedOn = lib.unique (lib.concatMap allDeps members);

  cargoFiles = [
    (root + "/.cargo/config.toml")
    (root + "/Cargo.toml")
    (root + "/Cargo.lock")
  ];
  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions (
      cargoFiles ++ map (m: craneLib.fileset.commonCargoSources (root + "/${m}")) members
    );
  };

  # The stubs hold no member version but the workspace-hack's (below), so a version bump leaves
  # them, and the deps derivations built from them, as they were: crane keeps versions in the
  # manifests it trims, and copies whichever Cargo.lock its source holds.
  pathDepKeys = lib.unique (
    lib.concatMap (
      dir: lib.concatMap (t: lib.attrNames (pathEntries t)) (tablesOf depKinds dir)
    ) members
  );
  unversioned =
    path:
    let
      n = lib.length path;
    in
    craneLib.filters.cargoTomlDefault path
    &&
      path != [
        "package"
        "version"
      ]
    &&
      path != [
        "workspace"
        "package"
        "version"
      ]
    # A member's requirement on another, as in `tender-core = { version = "…", path = … }`.
    && !(
      n >= 3
      && lib.last path == "version"
      && lib.elem (lib.elemAt path (n - 2)) pathDepKeys
      && lib.elem (lib.elemAt path (n - 3)) depKinds
    );
  lock = lib.importTOML (root + "/Cargo.lock");
  # The workspace-hack keeps its version: members require it by version, from crates.io, and the
  # root's [patch] points that requirement at it.
  hack = "crates/workspace-hack";
  unversionedLock = craneLib.writeTOML "Cargo.lock" (
    lock
    // {
      # A member's version, omitted from its manifest, defaults to 0.0.0.
      package = map (
        p: if p ? source || p.name == pnameOf hack then p else p // { version = "0.0.0"; }
      ) lock.package;
    }
  );

  # Cargo loads every member: those outside the closure are crane's stubs under their real
  # manifests, so the derivation sees no edit outside the closure.
  stubs = craneLib.mkDummySrc {
    src = lib.fileset.toSource {
      inherit root;
      fileset = lib.fileset.unions (
        [
          (root + "/.cargo/config.toml")
          (root + "/Cargo.toml")
        ]
        ++ map (m: craneLib.fileset.commonCargoSources (root + "/${m}")) members
      );
    };
    cargoLock = unversionedLock;
    cleanCargoTomlFilter = unversioned;
    extraDummyScript = "install -m 644 ${root + "/${hack}/Cargo.toml"} $out/${hack}/Cargo.toml";
  };
  srcFor =
    extra: dirs:
    let
      real = lib.fileset.toSource {
        inherit root;
        fileset = lib.fileset.unions (
          cargoFiles
          ++ extra
          ++ map (m: root + "/${m}/Cargo.toml") members
          ++ map (d: craneLib.fileset.commonCargoSources (root + "/${d}")) dirs
        );
      };
    in
    # Named like the others: cargo's fingerprints hold the directory it unpacks to.
    runCommand "source" { } ''
      mkdir $out
      cp -r --no-preserve=mode ${stubs}/. ${real}/. $out
    '';

  # tender-web's build script compiles the page with tsc, so every build of it needs both.
  web = "crates/web";
  pageOf = dirs: lib.optional (lib.elem web dirs) (root + "/${web}/page");
  tscOf = dirs: lib.optional (lib.elem web dirs) typescript;
  # tender-regtest's tests embed its compose files with include_str!.
  regtest = "crates/regtest";
  composeOf =
    dirs:
    lib.optionals (lib.elem regtest dirs) [
      (root + "/${regtest}/compose.yaml")
      (root + "/${regtest}/compose.test.yaml")
    ];

  common = {
    inherit version;
    strictDeps = true;
    # From the path source: reading Cargo.lock out of a derivation would import from it.
    cargoVendorDir = craneLib.vendorCargoDeps {
      inherit src;
      # A new rev is a new key: add its hash, or crane warns and fetches it at eval time.
      outputHashes = {
        "git+https://github.com/amackillop/bdk?rev=1028b3fa89c6c5386065a56ca3c2ad7700a3d767#1028b3fa89c6c5386065a56ca3c2ad7700a3d767" =
          "sha256-VVFqd3etOcYQekHmUvrfJxaewqQShVaXCSnrKIdo3Vg=";
        "git+https://github.com/amackillop/bitcoin-payment-instructions?rev=50562a8abd5804140d8363972b1e0218eea042ca#50562a8abd5804140d8363972b1e0218eea042ca" =
          "sha256-Tw6YuFOWEkV1xG/ALbnQ9jkZ3pU476s3Ij3T4YDR3/s=";
        "git+https://github.com/amackillop/corepc.git?rev=a3c8aa8#a3c8aa81b77b6f0a71c0b61f91948c7b57c200f2" =
          "sha256-ZwTBYCIlSduMQnp0InCSJfrfGJeS4Ak9lsSo0hUaTIQ=";
        "git+https://github.com/amackillop/rust-esplora-client?rev=1dcd91d090ebe2ac8c4194bdb3cbbab66b6ddcf6#1dcd91d090ebe2ac8c4194bdb3cbbab66b6ddcf6" =
          "sha256-EeKST8HtzKk6cgBfg2uzH0sZTaJP6vmw+GHii1/7WkQ=";
        "git+https://github.com/amackillop/rust-esplora-client?rev=6ad227829479b675c4cbdb3e21909e2858da2a65#6ad227829479b675c4cbdb3e21909e2858da2a65" =
          "sha256-UBnNENOZc4D8AMas3biG7XwCtNyvHKK8pomQ+Bb2FT4=";
        "git+https://github.com/amackillop/rust-lightning?rev=5e6e8039fdde89446be3dd32982141a80fd00965#5e6e8039fdde89446be3dd32982141a80fd00965" =
          "sha256-XKUQdneAFZq95zDN+Ar3DINxPu3VFBnuVaw99Sc9+i4=";
        "git+https://github.com/amackillop/vss-client.git?rev=e724f4f3d53c98b5c95c9b595c272ae1ebdabf1c#e724f4f3d53c98b5c95c9b595c272ae1ebdabf1c" =
          "sha256-/RbyMik+cL1kTU7es8I9DXDmxlBEPDsPSjeTRvYjvdg=";
      };
    };
  };

  # Each dependent's non-default --features set must appear here or downstream builds recompile the member.
  extraFeatures = {
    "crates/api" = [ "openapi" ];
    "crates/daemon" = [ "fault-injection" ];
    "crates/ldk-engine" = [ "storage-vss" ];
    "crates/node" = [
      "fault-injection"
      "storage-vss"
    ];
  };

  # The features a member's tests run with besides its defaults.
  testFeatures = {
    "crates/ldk-engine" = [ "storage-vss" ];
    "crates/node" = [ "storage-vss" ];
  };

  # A deps derivation and a chain of member artifacts per cargo profile: the binaries ship
  # in release, and the tests and lints run in dev, as in the dev shell.
  profiled =
    profile:
    let
      args =
        common
        // {
          CARGO_PROFILE = profile;
        }
        # Line tables keep file and line in backtraces at a fraction of full debuginfo's size.
        // lib.optionalAttrs (profile == "dev") { CARGO_PROFILE_DEV_DEBUG = "line-tables-only"; };
      deps = craneLib.buildDepsOnly (
        args
        // {
          dummySrc = stubs;
          pname = "tender";
          # Not the workspace's version, which would rebuild every dependency on a bump.
          version = "0";
        }
        # Clippy's wrapper covers every member, so cargo check's unit of the workspace-hack is
        # not the one the lints need. Its arguments must be the lints', which clippy-driver tracks.
        // lib.optionalAttrs (profile == "dev") {
          postBuild = ''
            cargoWithProfile clippy --locked -p ${pnameOf hack} -- --deny warnings
          '';
        }
      );
      artifacts = lib.genAttrs members (
        dir:
        craneLib.cargoBuild (
          args
          // chain deps artifacts (pathDeps dir)
          // {
            pname = pnameOf dir;
            src = srcFor (pageOf (closure [ dir ])) (closure [ dir ]);
            nativeBuildInputs = tscOf (closure [ dir ]);
            cargoExtraArgs = "--locked -p ${pnameOf dir}";
            postBuild = lib.concatMapStrings (f: ''
              cargoWithProfile build --locked -p ${pnameOf dir} --features ${f}
            '') (extraFeatures.${dir} or [ ]);
          }
        )
      );
    in
    {
      inherit args deps artifacts;
    };
  release = profiled "release";
  dev = profiled "dev";

  # Crane's inheritCargoArtifacts follows target.tar.zst.prev (re-decompressing deps per parent);
  # preConfigure runs after postPatch unpacks deps, so direct overlays keep epoch-1 mtimes.
  chain = deps: drvs: dirs: {
    cargoArtifacts = deps;
    preConfigure = lib.concatMapStrings (d: ''
      zstd -d "${drvs.${d}}/target.tar.zst" --stdout | tar -x -C "''${CARGO_TARGET_DIR:-target}"
    '') (closure dirs);
  };

  # Clippy reads only the nearest clippy.toml (checked on 1.99): a member listed here must keep its own.
  ownLints = [
    "crates/api"
    "crates/core"
    "crates/ldk-engine"
    "crates/node"
    "crates/web"
  ];

  # Each holds its member's check artifacts, which the lints of the members above it reuse.
  clippy = lib.genAttrs members (
    dir:
    craneLib.cargoClippy (
      dev.args
      // chain dev.deps clippy (allDeps dir)
      // {
        pname = pnameOf dir;
        # The member it checks, and whether its dev-dependencies are in it: `just rebuilds` holds an
        # edit's reach against both.
        passthru = {
          member = pnameOf dir;
          devDependencies = true;
        };
        src = srcFor (
          [ (root + "/clippy.toml") ]
          ++ lib.optional (lib.elem dir ownLints) (root + "/${dir}/clippy.toml")
          ++ pageOf (closure [ dir ] ++ closure (devDeps dir))
          ++ composeOf (closure [ dir ] ++ closure (devDeps dir))
        ) (closure [ dir ] ++ closure (devDeps dir));
        nativeBuildInputs = tscOf (closure [ dir ] ++ closure (devDeps dir));
        doInstallCargoArtifacts = lib.elem dir dependedOn;
        cargoExtraArgs = "--locked -p ${pnameOf dir}";
        cargoClippyExtraArgs = "--all-targets -- --deny warnings";
        postBuild = lib.concatMapStrings (f: ''
          cargoWithProfile clippy --locked -p ${pnameOf dir} --features ${f} --all-targets -- --deny warnings
        '') (extraFeatures.${dir} or [ ]);
      }
    )
  );

  test =
    dir:
    craneLib.cargoTest (
      dev.args
      // chain dev.deps dev.artifacts (allDeps dir)
      // {
        pname = pnameOf dir;
        passthru = {
          member = pnameOf dir;
          devDependencies = true;
        };
        # The cases proptest saved from failures, which commonCargoSources leaves out.
        src = srcFor (
          [ (lib.fileset.maybeMissing (root + "/${dir}/proptest-regressions")) ]
          ++ pageOf (closure [ dir ] ++ closure (devDeps dir))
          ++ composeOf (closure [ dir ] ++ closure (devDeps dir))
        ) (closure [ dir ] ++ closure (devDeps dir));
        nativeBuildInputs = tscOf (closure [ dir ] ++ closure (devDeps dir));
        doInstallCargoArtifacts = false;
        cargoExtraArgs =
          "--locked -p ${pnameOf dir}"
          + lib.concatMapStrings (f: " --features ${f}") (testFeatures.${dir} or [ ]);
      }
      // lib.optionalAttrs (dir == "crates/ldk-engine" && stdenv.hostPlatform.isLinux) {
        # lightning/_test_utils pulls bitcoinconsensus, which links libstdc++.
        LD_LIBRARY_PATH = lib.makeLibraryPath [ stdenv.cc.cc.lib ];
      }
    );

  package =
    dir: bin:
    craneLib.buildPackage (
      release.args
      // chain release.deps release.artifacts (pathDeps dir)
      // {
        pname = bin;
        src = srcFor (pageOf (closure [ dir ])) (closure [ dir ]);
        nativeBuildInputs = tscOf (closure [ dir ]);
        cargoExtraArgs = "--locked -p ${pnameOf dir} --bin ${bin}";
        doCheck = false;
        meta.mainProgram = bin;
      }
    );
  packages = {
    deps-dev = dev.deps;
    deps-release = release.deps;
    tender = package "crates/cli" "tender";
    tenderd = package "crates/daemon" "tenderd";
  };
  checkedMembers = lib.filter (dir: dir != hack) members;
in
{
  inherit packages;

  checks =
    lib.listToAttrs (
      lib.concatMap (dir: [
        (lib.nameValuePair "${pnameOf dir}-clippy" clippy.${dir})
        (lib.nameValuePair "${pnameOf dir}-test" (test dir))
      ]) checkedMembers
    )
    // {
      # Advisories need the network; `just audit` checks them.
      deny = craneLib.cargoDeny (
        common
        // {
          pname = "tender";
          src = srcFor [ (root + "/deny.toml") ] [ ];
        }
      );

      # The workspace-hack is current, and every member depends on it.
      hakari = craneLib.mkCargoDerivation (
        common
        // {
          pname = "tender-hakari";
          src = srcFor [ (root + "/.config/hakari.toml") ] [ ];
          cargoArtifacts = null;
          doInstallCargoArtifacts = false;
          buildPhaseCargoCommand = ''
            cargo hakari generate --diff
            cargo hakari manage-deps --dry-run
            cargo hakari verify
          '';
          nativeBuildInputs = [ cargo-hakari ];
        }
      );

      # The library built without its storage-sqlite and aws-lc-rs features; its library alone,
      # since the tests start wallets on the SQLite store. The workspace-hack still turns
      # LDK Node's on, so this checks the library's own gating, not LDK Node's.
      tender-node-stores = craneLib.cargoClippy (
        dev.args
        // chain dev.deps clippy (pathDeps "crates/node")
        // {
          pname = "tender-node-stores";
          passthru = {
            member = "tender-node";
            devDependencies = false;
          };
          src = srcFor [
            (root + "/clippy.toml")
            (root + "/crates/node/clippy.toml")
          ] (closure [ "crates/node" ]);
          doInstallCargoArtifacts = false;
          cargoExtraArgs = "--locked -p tender-node --no-default-features --features storage-vss";
          cargoClippyExtraArgs = "--lib -- --deny warnings";
        }
      );

      # Layout test with compact-graph on. Its deps layer on dev.deps so edits below tender-node
      # do not recompile LDK Node and lightning with a feature no other build enables.
      tender-node-compact-graph =
        let
          args = dev.args // {
            cargoExtraArgs = "--locked -p tender-node --features compact-graph";
          };
        in
        craneLib.mkCargoDerivation (
          builtins.removeAttrs args [ "cargoExtraArgs" ]
          // {
            pname = "tender-node-compact-graph";
            pnameSuffix = "-test";
            passthru = {
              member = "tender-node";
              devDependencies = true;
              # Its deps hold no member, so `just rebuilds` lets it compile the members it is built on.
              compilesMembers = true;
            };
            # Not buildDepsOnly, which sets cargoArtifacts to null and builds every dependency again.
            cargoArtifacts = craneLib.mkCargoDerivation (
              builtins.removeAttrs args [ "cargoExtraArgs" ]
              // {
                pname = "tender-compact-graph-deps";
                version = "0";
                src = stubs;
                cargoArtifacts = dev.deps;
                doInstallCargoArtifacts = true;
                buildPhaseCargoCommand = "cargoWithProfile test ${args.cargoExtraArgs} --lib --no-run";
              }
            );
            src = srcFor [ ] (closure [ "crates/node" ] ++ closure (devDeps "crates/node"));
            doInstallCargoArtifacts = false;
            doCheck = true;
            buildPhaseCargoCommand = "";
            # cargo test passes when its filter matches nothing; the stored log is coloured.
            checkPhaseCargoCommand = ''
              cargoWithProfile test ${args.cargoExtraArgs} --lib \
                tests::the_network_graph_is_laid_out_for_size_only_with_compact_graph -- --exact 2>&1 \
                | tee test.log
              sed 's/\x1b\[[0-9;]*m//g' test.log | grep -q '^test result: ok\. 1 passed;'
            '';
          }
        );

      # The page's TypeScript: compiled with its tests, which Node runs.
      web =
        runCommand "tender-web-page"
          {
            nativeBuildInputs = [
              nodejs
              typescript
            ];
            src = lib.fileset.toSource {
              root = root + "/${web}/page";
              fileset = root + "/${web}/page";
            };
          }
          ''
            cp -r --no-preserve=mode $src page
            tsc -b page/tsconfig.test.json
            shopt -s nullglob
            tests=(page/build/*.test.js)
            if [ "''${#tests[@]}" -eq 0 ]; then echo "error: tsc wrote no tests to page/build" >&2; exit 1; fi
            node --test "''${tests[@]}"
            touch $out
          '';

      fmt = craneLib.cargoFmt (
        common
        // {
          inherit src;
          pname = "tender";
        }
      );
    };
}
