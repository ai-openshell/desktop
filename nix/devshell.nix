# SPDX-License-Identifier: Apache-2.0

{
  perSystem =
    { pkgs, rustToolchain, ... }:
    {
      devShells.default = pkgs.mkShell {
        packages = [
          rustToolchain
          pkgs.cmakeMinimal
          pkgs.pkg-config
          pkgs.e2fsprogs
          pkgs.cargo-auditable
          pkgs.gh
          pkgs.jq
          pkgs.nodejs_24
          pkgs.oras
          pkgs.syft
        ];
        buildInputs = [ pkgs.z3 ];
      };
    };
}
