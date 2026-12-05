# The regtest network's images, and images.env naming each by a tag that dockerTools
# derives from the image's configuration; `just images` loads them.
{
  pkgs,
  ldkServer,
}:
let
  # `docker compose exec` finds commands by name in the image's packages; the entrypoint
  # is `exe` from the first.
  image =
    name: exe: packages:
    pkgs.dockerTools.streamLayeredImage {
      name = "tender-regtest-${name}";
      config = {
        Entrypoint = [ (pkgs.lib.getExe' (builtins.head packages) exe) ];
        Env = [ "PATH=${pkgs.lib.makeBinPath packages}" ];
      };
    };

  images = {
    BITCOIND = image "bitcoind" "bitcoind" [ pkgs.bitcoind ];
    ELECTRUM = image "fulcrum" "Fulcrum" [ (import ./fulcrum.nix { inherit pkgs; }) ];
    # cat hands the harness a node's macaroon and certificate.
    LDK_SERVER = image "ldk-server" "ldk-server" [
      ldkServer
      pkgs.coreutils
    ];
  };

  lines = pkgs.lib.mapAttrsToList (key: i: "${key}_IMAGE=${i.imageName}:${i.imageTag}") images;
  links = pkgs.lib.mapAttrsToList (_: i: "ln -s ${i} $out/${i.imageName}") images;
in
pkgs.runCommand "regtest-images" { } ''
  mkdir $out
  printf '%s\n' ${pkgs.lib.escapeShellArgs lines} > $out/images.env
  ${pkgs.lib.concatLines links}
''
