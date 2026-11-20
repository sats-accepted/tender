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

  # The members a member names by path in the given dependency tables, target-specific ones
  # included.
  pathDepsIn =
    kinds: dir:
    let
      m = manifest dir;
      tables = lib.concatMap (t: map (k: t.${k} or { }) kinds) (
        [ m ] ++ lib.attrValues (m.target or { })
      );
    in
    lib.unique (
      lib.concatMap (
        table:
        lib.mapAttrsToList (_: dep: memberAt (toString (root + "/${dir}/${dep.path}"))) (
          lib.filterAttrs (_: dep: dep ? path) table
        )
      ) tables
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
    (root + "/Cargo.toml")
    (root + "/Cargo.lock")
  ];
  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions (
      cargoFiles ++ map (m: craneLib.fileset.commonCargoSources (root + "/${m}")) members
    );
  };

  # Cargo loads every member: those outside the closure are crane's stubs under their real
  # manifests, so the derivation sees no edit outside the closure.
  stubs = craneLib.mkDummySrc { inherit src; };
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
          inherit src;
          pname = "wallet";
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
        pname = "wallet-merged";
        src = stubs;
        cargoArtifacts = lib.head parents;
        buildPhaseCargoCommand = lib.concatMapStrings (p: "inheritCargoArtifacts ${p}\n") (
          lib.tail parents
        );
        # The incremental archive keeps only files newer than the epoch; inherited ones are dated 1.
        doCompressAndInstallFullArchive = true;
      }
    );

  # Each holds its member's check artifacts, which the lints of the members above it reuse.
  clippy = lib.genAttrs members (
    dir:
    craneLib.cargoClippy (
      dev.args
      // {
        pname = pnameOf dir;
        src = srcFor [ (root + "/clippy.toml") ] (closure [ dir ] ++ closure (devDeps dir));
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
        src = srcFor [ ] (closure [ dir ] ++ closure (devDeps dir));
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
        src = srcFor [ ] (closure [ dir ]);
        cargoArtifacts = chain release.args release.deps release.artifacts (pathDeps dir);
        cargoExtraArgs = "--locked -p ${pnameOf dir} --bin ${bin}";
        doCheck = false;
        meta.mainProgram = bin;
      }
    );
  packages = {
    wallet = package "crates/cli" "wallet";
    walletd = package "crates/daemon" "walletd";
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
          pname = "wallet";
          src = srcFor [ (root + "/deny.toml") ] [ ];
        }
      );

      # The workspace-hack is current, and every member depends on it.
      hakari = craneLib.mkCargoDerivation (
        common
        // {
          pname = "wallet-hakari";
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

      fmt = craneLib.cargoFmt (
        common
        // {
          inherit src;
          pname = "wallet";
        }
      );
    };
}
