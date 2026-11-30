{
  description = "stagehand - run sets of local services side by side, behind a reverse proxy";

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

      # Programs stagehand runs: nginx is its reverse proxy, dnsmasq its name
      # server. The package puts them on stagehand's PATH.
      runtimeDeps = pkgs: [
        pkgs.nginx
        pkgs.dnsmasq
      ];
    in
    {
      packages = forAllSystems (pkgs: rec {
        stagehand = pkgs.rustPlatform.buildRustPackage {
          pname = cargoToml.package.name;
          version = cargoToml.package.version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;

          # rusqlite links against the nixpkgs sqlite, found via pkg-config.
          nativeBuildInputs = [
            pkgs.pkg-config
            pkgs.makeWrapper
          ];
          buildInputs = [ pkgs.sqlite ];
          # The worktree tests run git.
          nativeCheckInputs = [ pkgs.git ];

          postInstall = ''
            wrapProgram $out/bin/stagehand \
              --prefix PATH : ${pkgs.lib.makeBinPath (runtimeDeps pkgs)}
          '';

          meta.mainProgram = "stagehand";
        };
        default = stagehand;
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
            pkgs.git
            pkgs.awscli2 # `aws`
          ]
          ++ runtimeDeps pkgs;

          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
