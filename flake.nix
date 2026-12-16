# SPDX-License-Identifier: Apache-2.0

# The build environment for the desktop drivers, taken from ai-openshell/openshell's flake: the
# development shell with its cross toolchains (gnu and musl for x86_64 and aarch64, native on
# macOS). The CI builds the drivers in this shell, as OpenShell
# builds its release binaries. Keep nixpkgs and rust-overlay in step with OpenShell's flake.lock
# so its Cachix cache applies.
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
    # Proof of concept: the tmachine library from ai-openshell/openshell#6411.
    # It keeps its own inputs, so its layers match the ones core's CI caches.
    openshell.url = "github:ai-openshell/openshell/3a57c0fa0c3c9e83f635be44190f48f6ed59ba91";
  };

  outputs =
    {
      flake-utils,
      nixpkgs,
      rust-overlay,
      openshell,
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
        rustToolchain =
          ((pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
            targets = map (toolchain: toolchain.target) (builtins.attrValues toolchains);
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
        # This repository's tmachine environments, built with OpenShell's
        # tmachine library (its tests/tmachine/README.md).
        tmachine = openshell.lib.${system}.tmachine;
        additionalCa = import ./tests/tmachine/features/additional-ca.nix {
          inherit pkgs;
          inherit (tmachine) tmachineLib;
          dockerBases = [ ];
          podmanBases = [ ];
        };
        machines = tmachine.mkTmachine {
          environments = [
            (tmachine.mkEnvironment {
              name = "ubuntu-docker-rootful-additional-ca";
              base = tmachine.bases.ubuntu-docker-rootful;
              layers = additionalCa.layers tmachine.bases.ubuntu-docker-rootful;
            })
          ];
          installers = [
            tmachine.installers.binaries
            tmachine.installers.none
          ];
          testsuites = builtins.attrValues tmachine.testsuites;
        };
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
      in
      {
        # `nix run .#tmachine` and `.#openshell-test-runner` build these on
        # demand.
        legacyPackages.tmachine-envs = machines.environments;
        packages = {
          tmachine = machines.tmachine;
          openshell-test-runner = machines.testRunner;
        };

        devShells.default = pkgs.mkShellNoCC {
          packages = [ rustToolchain ] ++ devShellPackages;
          env = pkgs.lib.foldl' (env: toolchain: env // toolchain.env) { } (builtins.attrValues toolchains);
        };
      }
    );
}
