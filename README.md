# desktop
OpenShell desktop drivers

## CI

`.github/workflows/branch-checks.yml` mirrors OpenShell's branch checks: license headers, `cargo fmt`, `cargo clippy` and `cargo test`, then the OpenShell conformance suite against the Docker driver built here.

The conformance job checks out NVIDIA/OpenShell at `OPENSHELL_REV` (it needs the `deb-external-docker-driver` tmachine installer), builds OpenShell's packaged gateway, runtime images and `openshell-conformance` with its nix artifacts, builds the driver from this repository, and runs `openshell-test-runner` with `--environment ubuntu-docker-rootful --installer deb-external-docker-driver --family conformance --gateway openshell`. The installer runs the driver as a system service next to the packaged gateway. To reproduce it locally, run those steps in a checkout of OpenShell at that revision; the guest has the host's architecture.
