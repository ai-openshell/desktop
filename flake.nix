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
    # The guest kernel the VM driver boots. It keeps its own nixpkgs so the kernel is the one
    # that repository builds and tests.
    sandbox-kernels.url = "github:ai-openshell/sandbox-kernels/main";
  };

  outputs =
    {
      flake-utils,
      nixpkgs,
      rust-overlay,
      sandbox-kernels,
      ...
    }:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ] (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };
        coreRev =
          (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.dependencies.openshell-core.rev;
        # Each Linux image at quay.io/ai-openshell/sandbox:<rev> has one layer
        # containing only the static binary. macOS guests also run Linux.
        sandboxRev = "238e7ad868efd595e3f8df467493a0766724dba2";
        sandboxDigest =
          {
            x86_64 = "6a954e135f52e6ec4dd592533e6335924e3253d3b03d48d050ea5ac8e721fc75";
            aarch64 = "f065897675992ef444baca5820134b28238dc6c3894a48bdb93ffd89c323a0e1";
          }
          .${pkgs.stdenv.hostPlatform.parsed.cpu.name};
        sandboxLayer = pkgs.fetchurl {
          name = "openshell-sandbox.tar.gz";
          url = "https://quay.io/v2/ai-openshell/sandbox/blobs/sha256:${sandboxDigest}";
          sha256 = sandboxDigest;
        };
        sandboxBin = pkgs.runCommand "openshell-sandbox" { } ''
          tar -xOzf ${sandboxLayer} openshell-sandbox > "$out"
          chmod +x "$out"
        '';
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
        packages = pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          vm-kernel = sandbox-kernels.packages.${system}.linux-lts;
        };

        devShells.default = pkgs.mkShellNoCC {
          packages = [ rustToolchain ] ++ devShellPackages;
          env = pkgs.lib.foldl' (env: toolchain: env // toolchain.env) { } (builtins.attrValues toolchains);
          shellHook =
            if coreRev == sandboxRev then
              ''
                export OPENSHELL_SANDBOX_BIN_PATH="''${OPENSHELL_SANDBOX_BIN_PATH:-${sandboxBin}}"
              ''
            else
              ''
                echo "Warning: update sandboxRev and sandboxDigest in flake.nix for ${coreRev}. No default OPENSHELL_SANDBOX_BIN_PATH set." >&2
              '';
        };
      }
    );
}
