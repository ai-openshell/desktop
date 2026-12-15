# SPDX-License-Identifier: Apache-2.0

# The Desktop drivers use the release toolchains from ai-openshell/openshell. Keep nixpkgs and
# rust-overlay in step with OpenShell's flake.lock so its Cachix cache applies.
{
  description = "OpenShell desktop drivers build environment";

  nixConfig = {
    extra-substituters = [ "https://openshell.cachix.org" ];
    extra-trusted-public-keys = [
      "openshell.cachix.org-1:OAr5MunsfH5PZvUsfD08OtGx5RtcwdNZGJdU5FqLm5w="
    ];
  };

  inputs = {
    flake-utils.url = "github:numtide/flake-utils";
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      flake-utils,
      nixpkgs,
      rust-overlay,
      ...
    }:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ] (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };
        devShellPackages = with pkgs; [
          cargo-auditable
          # Build and inspect ext4 images in VM driver tests.
          e2fsprogs
          gh
          git
          # Required to find packages.
          pkg-config
          cmakeMinimal
          zlib
          openssl_3_5
          xz
          syft
          zstd
        ];
        rustToolchainFor =
          selectedToolchains:
          ((pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
            targets = map (toolchain: toolchain.target) (builtins.attrValues selectedToolchains);
          }).overrideAttrs
            {
              propagatedBuildInputs = [ ];
              depsHostHostPropagated = [ ];
              depsTargetTargetPropagated = [ ];
            };
        # openshelld bundles the gateway, so it needs what OpenShell's flake gives the gateway:
        # z3 for the prover, and AWS-LC (through openshell-crypto).
        buildInputs = { pkgs, stdenv }: [
          (pkgs.callPackage ./nix/pkgs/z3.nix { inherit stdenv; })
          (pkgs.callPackage ./nix/pkgs/aws-lc.nix { inherit stdenv; })
        ];
        inherit (import ./nix/toolchain) mkToolchain;
        toolchains = {
          x86_64-gnu = mkToolchain {
            pkgs = pkgs.pkgsCross.gnu64;
            inherit buildInputs;
          };
          x86_64-musl = mkToolchain {
            pkgs = pkgs.pkgsCross.musl64;
            inherit buildInputs;
          };
          aarch64-gnu = mkToolchain {
            pkgs = pkgs.pkgsCross.aarch64-multiplatform;
            inherit buildInputs;
          };
          aarch64-musl = mkToolchain {
            pkgs = pkgs.pkgsCross.aarch64-multiplatform-musl;
            inherit buildInputs;
          };
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
          aarch64-darwin = mkToolchain {
            inherit pkgs buildInputs;
          };
        };
        mkDevShell =
          selectedToolchains:
          pkgs.mkShellNoCC {
            packages = [ (rustToolchainFor selectedToolchains) ] ++ devShellPackages;
            env = pkgs.lib.foldl' (env: toolchain: env // toolchain.env) { } (builtins.attrValues selectedToolchains);
          };
      in
      {
        devShells.default = mkDevShell toolchains;
        # A native macOS release needs only the Darwin linker and libraries. On a cold cache,
        # preparing the Linux cross-compilers can exhaust the runner before Cargo starts.
        devShells.driver-binaries = mkDevShell (
          if pkgs.stdenv.hostPlatform.isDarwin then { inherit (toolchains) aarch64-darwin; } else toolchains
        );
      }
    );
}
