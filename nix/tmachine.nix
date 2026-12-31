# SPDX-License-Identifier: Apache-2.0

# The tmachine environments tests/suites/ci-matrix.yaml runs on, from OpenShell's tmachine module;
# see "tmachine environments" in CONTRIBUTING.md.
{ inputs, lib, ... }:
let
  inherit (inputs) openshell;
in
{
  imports = [ openshell.flakeModules.tmachine ];

  perSystem =
    {
      system,
      rustToolchain,
      mkGuestToolchain,
      ...
    }:
    let
      podmanUserns = import ./features/podman-userns.nix {
        inherit (openshell.lib.${system}.tmachine) tmachineLib;
      };
      cdi = import ./features/cdi {
        inherit (openshell.lib.${system}.tmachine) pkgs tmachineLib;
      };
      driverConfig = import ./features/driver-config.nix;
      ubuntuPodman = import ./ubuntu-podman.nix {
        inherit (openshell.lib.${system}.tmachine) pkgs tmachineLib bases;
      };

      # The Podman environments the driver suite runs on: a base and the features it needs. The
      # Ubuntu ones run Podman on crun; the runc ones below run the conformance suite only.
      podmanEnvironments = {
        fedora-podman-rootful.base = "fedora-podman-rootful";
        fedora-podman-rootless.base = "fedora-podman-rootless";
        ubuntu-podman-rootful = {
          base = ubuntuPodman.bases.crun.rootful;
          features = [ ubuntuPodman.features.rootful ];
        };
        ubuntu-podman-rootless = {
          base = ubuntuPodman.bases.crun.rootless;
          features = [ ubuntuPodman.features.rootless ];
        };
      };

      # <podman environment>-userns-<mode> sets the Podman gateway's user-namespace mode for the
      # Podman driver suite, and the additional destination CA whose delivery it checks in each
      # mode.
      podmanUsernsEnvironments = lib.listToAttrs (
        lib.mapCartesianProduct
          (
            { environment, mode }:
            lib.nameValuePair "${environment}-userns-${mode}" {
              inherit (podmanEnvironments.${environment}) base;
              features = podmanEnvironments.${environment}.features or [ ] ++ [
                podmanUserns.${mode}
                "additional-ca"
              ];
            }
          )
          {
            environment = builtins.attrNames podmanEnvironments;
            mode = builtins.attrNames podmanUserns;
          }
      );

      # <base>-<feature> for the feature suites (tests/suites/features) that need a feature:
      # cdi's devices and fixtures, and driver-config's driver settings.
      featureEnvironments = lib.listToAttrs (
        lib.mapCartesianProduct
          (
            { base, feature }:
            lib.nameValuePair "${base}-${feature.name}" {
              inherit base;
              features = [ feature ];
            }
          )
          {
            base = [
              "ubuntu-docker-rootful"
              "fedora-podman-rootful"
              "fedora-podman-rootless"
            ];
            feature = [
              cdi
              driverConfig
            ];
          }
      );

      # The guest's musl toolchain, for the runner's `build`, which cross-builds the driver suites'
      # test bundles for the guest (the host's architecture).
      guestMusl = mkGuestToolchain "musl";
    in
    {
      tmachine = {
        environments = {
          # The conformance rows, and the feature suites that need no feature, run on the plain
          # bases.
          ubuntu-docker-rootful.base = "ubuntu-docker-rootful";
          # Ubuntu 24.04 with the distribution's Podman and runc instead of crun.
          ubuntu-podman-rootful-runc = {
            base = ubuntuPodman.bases.runc.rootful;
            features = [ ubuntuPodman.features.rootful ];
          };
          ubuntu-podman-rootless-runc = {
            base = ubuntuPodman.bases.runc.rootless;
            features = [ ubuntuPodman.features.rootless ];
          };
          ubuntu-docker-rootful-additional-ca = {
            base = "ubuntu-docker-rootful";
            features = [ "additional-ca" ];
          };
        }
        // podmanEnvironments
        // podmanUsernsEnvironments
        // featureEnvironments;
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
