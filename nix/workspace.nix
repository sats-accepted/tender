# The workspace's crates, each built in a derivation of its own and chained through
# cargoArtifacts, so an edit rebuilds only the edited crate and the crates above it.
{
  lib,
  runCommand,
  craneLib,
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

  # The members a member names by path in its dependency tables, target-specific ones included.
  pathDeps =
    dir:
    let
      m = manifest dir;
      kinds = [
        "build-dependencies"
        "dependencies"
      ];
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
    dirs:
    let
      real = lib.fileset.toSource {
        inherit root;
        fileset = lib.fileset.unions (
          cargoFiles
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

  workspaceDeps = craneLib.buildDepsOnly (
    common
    // {
      inherit src;
      pname = "wallet";
    }
  );

  artifactsFor =
    dirs:
    let
      parents = reduce dirs;
    in
    if parents == [ ] then
      workspaceDeps
    else if lib.length parents == 1 then
      artifacts.${lib.head parents}
    else
      throw "no one member brings in all of: ${toString dirs}";

  artifacts = lib.genAttrs members (
    dir:
    craneLib.cargoBuild (
      common
      // {
        pname = pnameOf dir;
        src = srcFor (closure [ dir ]);
        cargoArtifacts = artifactsFor (pathDeps dir);
        cargoExtraArgs = "--locked -p ${pnameOf dir}";
      }
    )
  );

  package =
    dir: bin:
    craneLib.buildPackage (
      common
      // {
        pname = bin;
        src = srcFor (closure [ dir ]);
        cargoArtifacts = artifactsFor (pathDeps dir);
        cargoExtraArgs = "--locked -p ${pnameOf dir} --bin ${bin}";
        doCheck = false;
        meta.mainProgram = bin;
      }
    );
in
{
  packages = {
    wallet = package "crates/cli" "wallet";
    walletd = package "crates/daemon" "walletd";
  };
}
