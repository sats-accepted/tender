# The workspace's crates, each built in a derivation of its own and chained through
# cargoArtifacts, so an edit rebuilds only the edited crate and the crates above it.
{
  lib,
  runCommand,
  craneLib,
  cargo-hakari,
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

  closure = dirs: lib.unique (dirs ++ lib.concatMap (d: closure (pathDeps d)) dirs);
  # Drops the members another one in the list already brings in.
  reduce = dirs: lib.filter (d: !lib.any (o: o != d && lib.elem d (closure (pathDeps o))) dirs) dirs;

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

  common = {
    inherit version;
    strictDeps = true;
    # From the path source: reading Cargo.lock out of a derivation would import from it.
    cargoVendorDir = craneLib.vendorCargoDeps { inherit src; };
  };

  # A deps derivation and a chain of member artifacts per cargo profile: the binaries ship
  # in release, and the tests and lints run in dev, as in the dev shell.
  profiled =
    profile:
    let
      args = common // {
        CARGO_PROFILE = profile;
      };
      deps = craneLib.buildDepsOnly (
        args
        // {
          dummySrc = stubs;
          pname = "tender";
          # Not the workspace's version, which would rebuild every dependency on a bump.
          version = "0";
        }
      );
      artifacts = lib.genAttrs members (
        dir:
        craneLib.cargoBuild (
          args
          // {
            pname = pnameOf dir;
            src = srcFor [ ] (closure [ dir ]);
            cargoArtifacts = chain args deps artifacts (pathDeps dir);
            cargoExtraArgs = "--locked -p ${pnameOf dir}";
          }
        )
      );
    in
    {
      inherit args deps artifacts;
    };
  release = profiled "release";
  dev = profiled "dev";

  # The artifacts of the given members, out of a set of per-member derivations.
  chain =
    args: deps: drvs: dirs:
    let
      parents = map (d: drvs.${d}) (reduce dirs);
    in
    if parents == [ ] then
      deps
    else if lib.length parents == 1 then
      lib.head parents
    else
      merge args parents;

  # One target directory out of several, for a member whose dependencies no one member brings in.
  merge =
    args: parents:
    craneLib.mkCargoDerivation (
      args
      // {
        pname = "tender-merged";
        src = stubs;
        cargoArtifacts = lib.head parents;
        buildPhaseCargoCommand = lib.concatMapStrings (p: "inheritCargoArtifacts ${p}\n") (
          lib.tail parents
        );
        # The incremental archive keeps only files newer than the epoch; inherited ones are dated 1.
        doCompressAndInstallFullArchive = true;
      }
    );

  # Clippy reads only the nearest clippy.toml (checked on 1.99): a member listed here must keep its own.
  ownLints = [
    "crates/api"
    "crates/core"
    "crates/node"
  ];

  # Each holds its member's check artifacts, which the lints of the members above it reuse.
  clippy = lib.genAttrs members (
    dir:
    craneLib.cargoClippy (
      dev.args
      // {
        pname = pnameOf dir;
        # The member it checks, and whether its dev-dependencies are in it: `just rebuilds` holds an
        # edit's reach against both.
        passthru = {
          member = pnameOf dir;
          devDependencies = true;
        };
        src = srcFor (
          [ (root + "/clippy.toml") ] ++ lib.optional (lib.elem dir ownLints) (root + "/${dir}/clippy.toml")
        ) (closure [ dir ] ++ closure (devDeps dir));
        cargoArtifacts = chain dev.args dev.deps clippy (allDeps dir);
        cargoExtraArgs = "--locked -p ${pnameOf dir}";
        cargoClippyExtraArgs = "--all-targets -- --deny warnings";
      }
    )
  );

  test =
    dir:
    craneLib.cargoTest (
      dev.args
      // {
        pname = pnameOf dir;
        passthru = {
          member = pnameOf dir;
          devDependencies = true;
        };
        # The cases proptest saved from failures, which commonCargoSources leaves out.
        src = srcFor [ (lib.fileset.maybeMissing (root + "/${dir}/proptest-regressions")) ] (
          closure [ dir ] ++ closure (devDeps dir)
        );
        cargoArtifacts = chain dev.args dev.deps dev.artifacts (allDeps dir);
        cargoExtraArgs = "--locked -p ${pnameOf dir}";
      }
    );

  package =
    dir: bin:
    craneLib.buildPackage (
      release.args
      // {
        pname = bin;
        passthru.member = pnameOf dir;
        src = srcFor [ ] (closure [ dir ]);
        cargoArtifacts = chain release.args release.deps release.artifacts (pathDeps dir);
        cargoExtraArgs = "--locked -p ${pnameOf dir} --bin ${bin}";
        doCheck = false;
        meta.mainProgram = bin;
      }
    );
  packages = {
    tender = package "crates/cli" "tender";
    tenderd = package "crates/daemon" "tenderd";
  };
in
{
  inherit packages;

  checks =
    lib.listToAttrs (
      lib.concatMap (dir: [
        (lib.nameValuePair "${pnameOf dir}-clippy" clippy.${dir})
        (lib.nameValuePair "${pnameOf dir}-test" (test dir))
      ]) members
    )
    # The binaries as they ship, in release.
    // packages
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

      # The library built without its storage-filesystem and aws-lc-rs features; its library alone,
      # since the tests start wallets on the filesystem store. The workspace-hack still turns
      # LDK Node's on, so this checks the library's own gating, not LDK Node's.
      tender-node-stores = craneLib.cargoClippy (
        dev.args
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
          cargoArtifacts = chain dev.args dev.deps clippy (pathDeps "crates/node");
          cargoExtraArgs = "--locked -p tender-node --no-default-features --features storage-sqlite,storage-vss";
          cargoClippyExtraArgs = "--lib -- --deny warnings";
        }
      );

      fmt = craneLib.cargoFmt (
        common
        // {
          inherit src;
          pname = "tender";
        }
      );
    };
}
