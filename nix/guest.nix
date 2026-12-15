# SPDX-License-Identifier: Apache-2.0

{
  perSystem =
    {
      pkgs,
      system,
      rustToolchain,
      ...
    }:
    let
      manifest = builtins.fromTOML (builtins.readFile ../Cargo.toml);
      inherit (manifest.workspace.dependencies.openshell-core) rev;
      openshell = builtins.getFlake "github:ai-openshell/openshell/${rev}";
      inherit (openshell.inputs.nixpkgs.legacyPackages.${system}) pkgsCross;
      inherit (import "${openshell}/nix/toolchain") mkToolchain;

      # tmachine copies only openshelld into the guest, without its Nix store dependencies.
      toolchain = mkToolchain {
        pkgs =
          if pkgs.stdenv.hostPlatform.isx86_64 then pkgsCross.gnu64 else pkgsCross.aarch64-multiplatform;
        buildInputs = { pkgs, stdenv }: [
          (pkgs.callPackage "${openshell}/nix/pkgs/z3.nix" { inherit stdenv; })
          (pkgs.callPackage "${openshell}/nix/pkgs/aws-lc.nix" { inherit stdenv; })
        ];
      };
    in
    {
      devShells = pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        guest = pkgs.mkShell {
          packages = [
            rustToolchain
            pkgs.cargo-auditable
            pkgs.syft
          ];
          inherit (toolchain) env;
        };
      };
    };
}
