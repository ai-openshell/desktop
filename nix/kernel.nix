# SPDX-License-Identifier: Apache-2.0

{ inputs, ... }:
{
  perSystem =
    { pkgs, system, ... }:
    {
      packages = pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        vm-kernel = inputs.sandbox-kernels.packages.${system}.linux-lts;
        # The runtime archive the VM driver embeds, which carries umoci.
        vm-runtime = pkgs.callPackage ./pkgs/vm-runtime.nix { };
      };
    };
}
