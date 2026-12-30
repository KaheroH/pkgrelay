{
  description = "pkgrelay - package proxy for private forges";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    (flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };
        buildInputs = [ pkgs.openssl ];
        nativeBuildInputs = [ pkgs.pkg-config ];
      in
      {
        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = "pkgrelay";
          version = "0.1.0";
          src = ./.;
          cargoLock = {
            lockFile = ./Cargo.lock;
            # git dependencies need a fixed-output hash; update it whenever the flowmap rev changes.
            outputHashes."flowmap-0.1.0" = "sha256-CTCoKRRZI4aR9meGn0DqM22nmVobyb3zna0+rBZW0BI=";
          };
          inherit buildInputs nativeBuildInputs;
          meta = {
            description = "Package proxy for private forges (Go modules from GitLab/GitHub)";
            license = pkgs.lib.licenses.mit;
            mainProgram = "pkgrelay";
          };
        };

        devShells.default = pkgs.mkShell {
          inherit buildInputs;
          nativeBuildInputs = nativeBuildInputs ++ [ pkgs.cargo pkgs.rustc pkgs.clippy pkgs.rustfmt pkgs.rust-analyzer pkgs.go ];
        };
      })) // {
      nixosModules.default = import ./nix/module.nix self;
    };
}
