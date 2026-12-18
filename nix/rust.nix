# SPDX-License-Identifier: Apache-2.0

{ inputs, ... }:
{
  perSystem =
    { pkgs, system, ... }:
    let
      inherit (inputs) openshell;
      rust = inputs.rust-overlay.lib.mkRustBin { } pkgs;
      inherit (openshell.inputs.nixpkgs.legacyPackages.${system}) pkgsCross;
      inherit (import "${openshell}/nix/toolchain") mkToolchain;
      crossSystems = {
        x86_64 = {
          gnu = "gnu64";
          musl = "musl64";
        };
        aarch64 = {
          gnu = "aarch64-multiplatform";
          musl = "aarch64-multiplatform-musl";
        };
      };
    in
    {
      _module.args = {
        rustToolchain = rust.fromRustupToolchainFile ../rust-toolchain.toml;

        # The cross toolchain for a Linux guest of the host's architecture, with the given libc
        # ("gnu" or "musl"), as OpenShell builds its own (its flake's `toolchains`). OpenShell does
        # not export those yet, so this is the one place that reaches into its nix/ files.
        mkGuestToolchain =
          libc:
          mkToolchain {
            pkgs = pkgsCross.${crossSystems.${pkgs.stdenv.hostPlatform.parsed.cpu.name}.${libc}};
            buildInputs = { pkgs, stdenv }: [
              (pkgs.callPackage "${openshell}/nix/pkgs/z3.nix" { inherit stdenv; })
              (pkgs.callPackage "${openshell}/nix/pkgs/aws-lc.nix" { inherit stdenv; })
            ];
          };
      };
    };
}
