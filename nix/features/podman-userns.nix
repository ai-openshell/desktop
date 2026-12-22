# SPDX-License-Identifier: Apache-2.0

# The Podman gateway's user-namespace mode, for the Podman driver suite
# (tests/suites/drivers/podman): one feature per mode, published to the tests as
# OPENSHELL_TEST_PODMAN_USERNS. A feature attrset for OpenShell's tmachine module, built with
# OpenShell's tmachineLib.
{ tmachineLib }:
builtins.mapAttrs
  (mode: settings: {
    name = "podman-userns";
    podman = {
      driverSettings = settings;
      files = [
        (tmachineLib.testEnvFile "podman-userns" {
          OPENSHELL_TEST_PODMAN_USERNS = mode;
        })
      ];
    };
  })
  {
    default = null;
    auto.userns = "auto";
    keep-id.userns = "keep-id";
    private = {
      userns = "private";
      uidmap = [
        "0:0:1"
        "1:1:65535"
      ];
      gidmap = [
        "0:0:1"
        "1:1:65535"
      ];
    };
  }
