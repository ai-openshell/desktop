# SPDX-License-Identifier: Apache-2.0

# The tmachine environments tests/suites/ci-matrix.yaml runs on, and the tmachine and
# openshell-test-runner wrappers, from OpenShell's tmachine flake-parts module (see "Using tmachine
# from another repository" in OpenShell's tests/tmachine/README.md). The environments use only
# OpenShell's bases and features, so each is OpenShell's derivation and its pieces come from
# OpenShell's Cachix. The module sets legacyPackages.tmachine-envs and packages.tmachine,
# openshell-test-runner, openshell-test-runner-prebuilt and openshell-test-matrix.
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
