{
  description = "SystemL — systemd-compatible user-mode service manager for macOS";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # Only for `checks`: the module is evaluated in the real thing.
    home-manager = {
      url = "github:nix-community/home-manager";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      rust-overlay,
      home-manager,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };
        rust = pkgs.rust-bin.stable.latest.default.override {
          extensions = [
            "rust-src"
            "clippy"
            "rustfmt"
          ];
        };
      in
      {
        devShells.default = pkgs.mkShell {
          buildInputs = [
            rust
          ]
          ++ (with pkgs; [
            pkg-config
            cargo-nextest
            cargo-watch
            nixfmt
          ]);
          nativeBuildInputs = with pkgs; [ pkg-config ];
        };

        packages = {
          default = self.packages.${system}.systeml;
          systeml = pkgs.callPackage ./nix/package.nix { };
        };

        checks = {
          home-manager-module = pkgs.callPackage ./nix/home-manager-check.nix {
            inherit home-manager;
            module = self.homeManagerModules.default;
          };
          sd-switch-shim = pkgs.callPackage ./nix/sd-switch-check.nix {
            inherit (self.packages.${system}) systeml;
          };
        };

        formatter = pkgs.nixfmt;
      }
    )
    // {
      homeManagerModules.default = import ./nix/home-manager-module.nix;
      homeManagerModules.systeml = self.homeManagerModules.default;
    };
}
