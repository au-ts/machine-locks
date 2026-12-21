{
  description = "Server for locking mq.sh and iq.sh.";

  inputs = {
    nix-github-actions.url = "github:nix-community/nix-github-actions";
    nix-github-actions.inputs.nixpkgs.follows = "nixpkgs";
    nixpkgs.url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
  };

  outputs = inputs: {
    githubActions = inputs.nix-github-actions.lib.mkGithubMatrix {
      checks = inputs.nixpkgs.lib.getAttrs [
        "x86_64-linux"
        "x86_64-darwin"
        "aarch64-linux"
        "aarch64-darwin"
      ] inputs.self.packages;
    };

    devShells = builtins.mapAttrs (system: pkgs: {
      default = pkgs.mkShell {
        packages = with pkgs; [
          rustc
          cargo
          rustfmt
          clippy
          rust-analyzer
          sqlx-cli
          openssl
          pkg-config
        ];
      };
    }) inputs.nixpkgs.legacyPackages;

    packages = builtins.mapAttrs (
      system: pkgs:
      let
        # Ignore files that do not affect build output
        ignoreSrc = pkgs.nix-gitignore.gitignoreSource [
          "*.nix"
          "test/**"
          "*.md"
        ];
      in
      {
        server = pkgs.rustPlatform.buildRustPackage {
          pname = "machine-locks-server";
          src = ignoreSrc ./.;
          version = "0.1.0";
          nativeBuildInputs = [
            pkgs.pkg-config
          ];
          buildInputs = [
            pkgs.sqlite
          ];
          doCheck = false;
          buildAndTestSubdir = "machine_locks_server";
          cargoLock = {
            lockFile = ./Cargo.lock;
          };
        };

        client = pkgs.rustPlatform.buildRustPackage {
          pname = "machine-locks-client";
          src = ignoreSrc ./.;
          version = "0.1.0";
          buildAndTestSubdir = "machine_locks_client";
          nativeBuildInputs = [
            pkgs.pkg-config
          ];
          doCheck = false;
          buildInputs = [
            pkgs.aws-lc
            pkgs.openssl
          ];
          cargoLock = {
            lockFile = ./Cargo.lock;
          };
        };
      }
    ) inputs.nixpkgs.legacyPackages;
  };
}
