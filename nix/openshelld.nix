# SPDX-License-Identifier: Apache-2.0

{ inputs, ... }:
{
  perSystem =
    {
      pkgs,
      inputs',
      rustToolchain,
      ...
    }:
    let
      inherit (inputs) openshell;
      inherit (pkgs.stdenv.hostPlatform.rust) cargoShortTarget cargoEnvVarTarget;
      linker = "CARGO_TARGET_${cargoEnvVarTarget}_LINKER";
      # OpenShell's shell exports several toolchains. Only bring in the native target.
      toolchainEnv = pkgs.lib.filterAttrs (
        name: _: name == linker || pkgs.lib.hasSuffix "_${pkgs.lib.toLower cargoEnvVarTarget}" name
      ) inputs'.openshell.devShells.default;
      craneLib = (inputs.crane.mkLib pkgs).overrideToolchain rustToolchain;

      # umoci runs inside the Linux guest, including on Apple Silicon hosts.
      guestPkgs =
        if pkgs.stdenv.hostPlatform.isDarwin then pkgs.pkgsCross.aarch64-multiplatform else pkgs;
      vmRuntime = pkgs.runCommand "openshelld-vm-runtime" { } ''
        mkdir -p "$out"
        ${pkgs.zstd}/bin/zstd -19 ${guestPkgs.pkgsStatic.umoci}/bin/umoci -o "$out/umoci.zst"
      '';

      cargoVendorDir = craneLib.vendorCargoDeps {
        cargoLock = ../Cargo.lock;
        overrideVendorGitCheckout =
          packages: drv:
          if
            (builtins.head packages).source == "git+https://github.com/ai-openshell/openshell#${openshell.rev}"
          then
            drv.overrideAttrs {
              src = openshell.outPath;
              # Crane vendors each crate separately, outside the workspace containing proto/.
              postPatch = ''
                substituteInPlace crates/openshell-{core,driver-launch,server}/build.rs \
                  --replace-fail '"../../proto"' '"${openshell}/proto"'
              '';
            }
          else
            drv;
      };
    in
    {
      packages.openshelld = craneLib.buildPackage {
        pname = "openshelld";
        version = (builtins.fromTOML (builtins.readFile ../Cargo.toml)).workspace.package.version;
        src = pkgs.lib.fileset.toSource {
          root = ../.;
          fileset = pkgs.lib.fileset.unions [
            ../Cargo.toml
            ../Cargo.lock
            ../crates
          ];
        };
        inherit cargoVendorDir;
        passthru = { inherit toolchainEnv; };
        # With --target, RUSTFLAGS leaves build scripts and proc macros on the Nix linker.
        env = builtins.removeAttrs toolchainEnv [ linker ] // {
          RUSTFLAGS = "-Clinker=${toolchainEnv.${linker}}";
          OPENSHELL_VM_RUNTIME_COMPRESSED_DIR = vmRuntime;
        };
        nativeBuildInputs = [ pkgs.cargo-auditable ];
        cargoBuildCommand = "cargo auditable build --release";
        cargoExtraArgs = "--locked --target ${cargoShortTarget} -p openshell-desktop --bin openshelld";
        doCheck = false;
      };
    };
}
