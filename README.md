# desktop

The OpenShell desktop compute drivers: Docker, Podman and VM, with the code they share
(`openshell-container-runtime`) and the VM runtime build scripts. They were moved from
[ai-openshell/openshell](https://github.com/ai-openshell/openshell) with their history, from the
v0.1.11 release; `hack/migration/FREEZE` records the commit.

The crates depend on OpenShell's platform crates (`openshell-core`, `openshell-driver-sdk`,
`openshell-driver-launch` and others) through git dependencies pinned to one OpenShell commit in the
root `Cargo.toml`. The gateway launches the drivers as separate processes (see each driver's README).

```sh
cargo build --workspace
cargo test --workspace
```

The VM driver's tests build ext4 images and need `mke2fs` (e2fsprogs 1.43 or newer).

## CI

`ci.yml` checks the license headers, runs `cargo fmt`, `cargo clippy` and `cargo test`, and lints the
workflows. `driver-build-test.yml` builds the Docker and Podman drivers and the VM guest init as OpenShell
builds its release binaries (in the flake's dev shell, with its cross toolchains), and the VM driver
on Linux and macOS. It then runs OpenShell's conformance suite on OpenShell's tmachine, with the
drivers built here replacing the ones in OpenShell's packaged gateway: the Docker driver on
`ubuntu-docker-rootful` with the deb, and the Podman driver on `fedora-podman-rootful` and
`fedora-podman-rootless` with the rpm. The packaged gateway launches the replaced driver from
`/usr/libexec/openshell`.

Nothing from OpenShell is built here. The gateway packages, the runtime images and
`openshell-conformance` come from OpenShell's published test-inputs bundle
(`ghcr.io/ai-openshell/openshell/test-inputs:<sha>`, which does not expire), selected by
`OPENSHELL_TEST_INPUTS` in `driver-build-test.yml`; tmachine is checked out at `OPENSHELL_REV`. The VM driver
build takes `openshell-sandbox` and `openshell-supervisor` from an OpenShell run whose id is the
default of `openshell-run-id` in `driver-build-test.yml` (two places); those artifacts expire after about five days, so pass a recent
run's id as the `openshell-run-id` input when they are gone. Keep the pins together: the `rev` of
the OpenShell git dependencies in `Cargo.toml`, `OPENSHELL_REV` and `OPENSHELL_TEST_INPUTS`.
