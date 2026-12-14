# The regtest network's images, and images.env naming each by a tag that dockerTools
# derives from the image's configuration; `just images` loads them.
{
  pkgs,
  ldkServer,
  rgsServer,
}:
let
  # `docker compose exec` finds commands by name in the image's packages; the entrypoint
  # is `exe` from the first.
  image =
    name: exe: packages: attrs:
    pkgs.dockerTools.streamLayeredImage (
      pkgs.lib.recursiveUpdate {
        name = "tender-regtest-${name}";
        config = {
          Entrypoint = [ (pkgs.lib.getExe' (builtins.head packages) exe) ];
          Env = [ "PATH=${pkgs.lib.makeBinPath packages}" ];
        };
      } attrs
    );

  # LDK Node fetches `<url>/<timestamp>`; the server writes `<timestamp>.bin`.
  nginxConf = pkgs.writeText "rgs-nginx.conf" ''
    pid /tmp/nginx.pid;
    error_log stderr;
    events {}
    http {
      access_log off;
      client_body_temp_path /tmp;
      proxy_temp_path /tmp;
      fastcgi_temp_path /tmp;
      uwsgi_temp_path /tmp;
      scgi_temp_path /tmp;
      server {
        listen 8080;
        root /tmp/rgs/symlinks/v2;
        location / { try_files $uri.bin =404; }
      }
    }
  '';

  # The snapshot server, its PostgreSQL and the nginx serving its snapshots, all in /tmp, a
  # tmpfs: each start rebuilds the graph from its peer's gossip.
  rgs = pkgs.writeShellApplication {
    name = "rgs";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.nginx
      pkgs.postgresql
      rgsServer
    ];
    text = ''
      initdb --pgdata=/tmp/pg --username=rgs --auth=trust --no-locale > /dev/null
      pg_ctl --pgdata=/tmp/pg --options="-k /tmp -c listen_addresses=" --wait --silent start
      createdb --host=/tmp --username=rgs rgs
      mkdir /tmp/rgs
      nginx -e stderr -c ${nginxConf}
      export RAPID_GOSSIP_SYNC_SERVER_DB_HOST=/tmp RAPID_GOSSIP_SYNC_SERVER_DB_USER=rgs \
        RAPID_GOSSIP_SYNC_SERVER_DB_NAME=rgs RAPID_GOSSIP_SYNC_SERVER_CACHES_PATH=/tmp/rgs
      exec rapid-gossip-sync-server
    '';
  };

  images = {
    BITCOIND = image "bitcoind" "bitcoind" [ pkgs.bitcoind ] { };
    ELECTRUM = image "fulcrum" "Fulcrum" [ (import ./fulcrum.nix { inherit pkgs; }) ] { };
    ESPLORA = image "esplora" "electrs" [ (import ./esplora.nix { inherit pkgs; }) ] { };
    # cat hands the harness a node's macaroon and certificate.
    LDK_SERVER = image "ldk-server" "ldk-server" [
      ldkServer
      pkgs.coreutils
    ] { };
    # PostgreSQL refuses to run as root and runs commands with /bin/sh; curl is the
    # healthcheck's.
    RGS =
      image "rgs" "rgs"
        [
          rgs
          pkgs.curl
        ]
        {
          contents = with pkgs.dockerTools; [
            binSh
            fakeNss
          ];
          config.User = "nobody";
        };
  };

  lines = pkgs.lib.mapAttrsToList (key: i: "${key}_IMAGE=${i.imageName}:${i.imageTag}") images;
  links = pkgs.lib.mapAttrsToList (_: i: "ln -s ${i} $out/${i.imageName}") images;
in
pkgs.runCommand "regtest-images" { } ''
  mkdir $out
  printf '%s\n' ${pkgs.lib.escapeShellArgs lines} > $out/images.env
  ${pkgs.lib.concatLines links}
''
