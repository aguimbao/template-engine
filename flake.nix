{
  inputs = {
    repository.url = "github:aguimbao/repository";
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    devenv.url = "github:cachix/devenv";
    devenv.inputs.nixpkgs.follows = "nixpkgs";
  };
  outputs = inputs@{ flake-parts, devenv, repository, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      imports = [ devenv.flakeModule repository.flakeModules.default repository.flakeModules.rust ];
      systems = [ "x86_64-linux" "aarch64-linux" ];
      perSystem = { config, pkgs, ... }: {
        packages.devcontainer = config.devenv.shells.default.files.".devcontainer/devcontainer.json".file;
        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = "template-engine";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ./tests ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          nativeCheckInputs = [ pkgs.gitMinimal pkgs.age ];
          nativeBuildInputs = [ pkgs.makeWrapper ];
          postInstall = ''
            wrapProgram $out/bin/template-engine --suffix PATH : ${pkgs.lib.makeBinPath [ pkgs.gitMinimal pkgs.age ]}
          '';
        };
        devenv.shells.default.packages = [ pkgs.age ];
        devenv.shells.default.enterTest = "check-rust";
        devenv.shells.default.devcontainer.settings.updateContentCommand =
          "nix develop --impure --no-update-lock-file -c devenv test";
      };
    };
}
