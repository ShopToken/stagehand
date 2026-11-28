{
  description = "maestro - a Rust CLI using SQLite, with nginx";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);

      # nginx running unprivileged in the foreground, with all of its state
      # (pid file, temp dirs) under the prefix passed by the wrapper script.
      nginxConf =
        pkgs:
        pkgs.writeText "nginx.conf" ''
          daemon off;
          pid nginx.pid;
          error_log stderr info;

          events { }

          http {
            include ${pkgs.nginx}/conf/mime.types;
            default_type application/octet-stream;
            access_log /dev/stdout;

            client_body_temp_path client_body;
            proxy_temp_path proxy;
            fastcgi_temp_path fastcgi;
            uwsgi_temp_path uwsgi;
            scgi_temp_path scgi;

            server {
              listen 127.0.0.1:8080;

              # Placeholder: replace with `root`, `proxy_pass`, etc.
              location / {
                default_type text/plain;
                return 200 "maestro nginx ok\n";
              }
            }
          }
        '';

      # `maestro-nginx`: start nginx with the config above. State goes in
      # ./.nginx unless MAESTRO_NGINX_STATE is set. Extra args are passed on
      # (e.g. `maestro-nginx -t` to check the config).
      nginxRunner =
        pkgs:
        pkgs.writeShellApplication {
          name = "maestro-nginx";
          runtimeInputs = [ pkgs.nginx ];
          text = ''
            state="''${MAESTRO_NGINX_STATE:-$PWD/.nginx}"
            mkdir -p "$state"
            exec nginx -p "$state" -c ${nginxConf pkgs} -e stderr "$@"
          '';
        };
    in
    {
      packages = forAllSystems (pkgs: rec {
        maestro = pkgs.rustPlatform.buildRustPackage {
          pname = cargoToml.package.name;
          version = cargoToml.package.version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;

          # rusqlite links against the nixpkgs sqlite, found via pkg-config.
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.sqlite ];

          meta.mainProgram = "maestro";
        };
        nginx = nginxRunner pkgs;
        default = maestro;
      });

      apps = forAllSystems (pkgs: {
        nginx = {
          type = "app";
          program = pkgs.lib.getExe (nginxRunner pkgs);
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            pkgs.rust-analyzer
            pkgs.pkg-config
            pkgs.sqlite # library + `sqlite3` shell
            pkgs.nginx
            (nginxRunner pkgs)
            pkgs.git
            pkgs.awscli2 # `aws`
          ];

          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
