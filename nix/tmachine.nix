# SPDX-License-Identifier: Apache-2.0

# The tmachine environments tests/suites/ci-matrix.yaml runs on, from OpenShell's tmachine module;
# see "tmachine environments" in CONTRIBUTING.md.
{ inputs, lib, ... }:
let
  inherit (inputs) openshell;

  # <podman base>-userns-<mode> sets the Podman gateway's user-namespace mode for the Podman
  # driver suite, and the additional destination CA whose delivery it checks in each mode.
  podmanUsernsEnvironments = lib.listToAttrs (
    lib.mapCartesianProduct
      (
        { base, mode }:
        lib.nameValuePair "${base}-userns-${mode}" {
          inherit base;
          features = [
            "podman-userns.${mode}"
            "additional-ca"
          ];
        }
      )
      {
        base = [
          "fedora-podman-rootful"
          "fedora-podman-rootless"
        ];
        mode = [
          "default"
          "auto"
          "keep-id"
          "private"
        ];
      }
  );
in
{
  imports = [ openshell.flakeModules.tmachine ];

  # OpenShell's Cachix push filter, which setup-nix reads, so this repository keeps the same store
  # paths out of the shared cache.
  flake.lib.cachixPushFilter = openshell.lib.cachixPushFilter;

  perSystem =
    { rustToolchain, mkGuestToolchain, ... }:
    let
      # The guest's musl toolchain, for the runner's `build`, which cross-builds the driver suites'
      # test bundles for the guest (the host's architecture).
      guestMusl = mkGuestToolchain "musl";
    in
    {
      tmachine = {
        environments = {
          # The conformance rows run on the plain bases.
          ubuntu-docker-rootful.base = "ubuntu-docker-rootful";
          fedora-podman-rootful.base = "fedora-podman-rootful";
          fedora-podman-rootless.base = "fedora-podman-rootless";
          ubuntu-docker-rootful-additional-ca = {
            base = "ubuntu-docker-rootful";
            features = [ "additional-ca" ];
          };
        }
        // podmanUsernsEnvironments;
        # binaries installs the CLI, the gateway (openshelld, with the drivers built in) and the
        # sandbox binary for the matrix rows; none installs nothing, for booting an environment
        # locally (`nix run .#tmachine -- test <environment> none boot`).
        installers = [
          "binaries"
          "none"
        ];
        runner = {
          runtimeInputs = [ (rustToolchain.override { targets = [ guestMusl.target ]; }) ];
          runtimeEnv = guestMusl.env;
        };
      };
    };
}
