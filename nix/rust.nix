# SPDX-License-Identifier: Apache-2.0

{ inputs, ... }:
{
  perSystem =
    { pkgs, ... }:
    let
      rust = inputs.rust-overlay.lib.mkRustBin { } pkgs;
    in
    {
      _module.args.rustToolchain = rust.fromRustupToolchainFile ../rust-toolchain.toml;
    };
}
