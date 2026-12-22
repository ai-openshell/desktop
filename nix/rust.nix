# SPDX-License-Identifier: Apache-2.0

{ inputs, ... }:
{
  perSystem =
    { pkgs, system, ... }:
    let
      inherit (inputs) openshell;
      rust = inputs.rust-overlay.lib.mkRustBin { } pkgs;
    in
    {
      _module.args = {
        rustToolchain = rust.fromRustupToolchainFile ../rust-toolchain.toml;

        # OpenShell's cross toolchain for a Linux guest of the host's architecture, with the
        # given libc ("gnu" or "musl").
        mkGuestToolchain =
          libc:
          openshell.lib.${system}.tmachine.toolchains."${pkgs.stdenv.hostPlatform.parsed.cpu.name}-${libc}";
      };
    };
}
