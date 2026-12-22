# SPDX-License-Identifier: Apache-2.0

{
  perSystem =
    {
      pkgs,
      rustToolchain,
      mkGuestToolchain,
      ...
    }:
    let
      # tmachine copies only openshelld into the guest, without its Nix store dependencies.
      toolchain = mkGuestToolchain "gnu";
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
