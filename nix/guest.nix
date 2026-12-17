# SPDX-License-Identifier: Apache-2.0

{
  perSystem =
    {
      pkgs,
      self',
      rustToolchain,
      ...
    }:
    {
      devShells = pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        guest = pkgs.mkShell {
          packages = [
            rustToolchain
            pkgs.cargo-auditable
            pkgs.syft
          ];
          env = self'.packages.openshelld.toolchainEnv;
        };
      };
    };
}
