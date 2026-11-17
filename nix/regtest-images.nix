# The regtest network's images, and images.env naming each by a tag that dockerTools
# derives from the image's configuration; `just images` loads them.
{
  pkgs,
  ldkServer,
}:
let
  # `docker compose exec` finds commands by name in the image's packages; the entrypoint
  # is `name` from the first.
  image =
    name: packages:
    pkgs.dockerTools.streamLayeredImage {
      name = "wallet-regtest-${name}";
      config = {
        Entrypoint = [ (pkgs.lib.getExe' (builtins.head packages) name) ];
        Env = [ "PATH=${pkgs.lib.makeBinPath packages}" ];
      };
    };

  images = {
    BITCOIND = image "bitcoind" [ pkgs.bitcoind ];
    ELECTRS = image "electrs" [ pkgs.electrs ];
    # cat hands the harness a node's macaroon and certificate.
    LDK_SERVER = image "ldk-server" [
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
