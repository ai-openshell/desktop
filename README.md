# desktop

The OpenShell desktop compute drivers: Docker, Podman and VM, with the code they share
(`openshell-container-runtime`) and the VM runtime build scripts. They were moved from
[ai-openshell/openshell](https://github.com/ai-openshell/openshell) with their history, from the
v0.1.11 release; `hack/migration/FREEZE` records the commit.

The crates depend on OpenShell's platform crates (`openshell-core`, `openshell-driver-sdk`,
`openshell-driver-launch` and others) through Git dependencies locked to the OpenShell revision in
`flake.lock`. The gateway launches the drivers as separate processes (see each driver's README).

```sh
cargo build --workspace
cargo test --workspace
```

The VM driver's tests build ext4 images and need `mke2fs` (e2fsprogs 1.43 or newer).

## CI

`ci.yml` checks the license headers, runs `nix flake check`, `cargo fmt`, `cargo clippy` and `cargo test`, and lints the
workflows. `driver-build-test.yml` builds `openshelld`, the gateway with the Docker, Podman and VM drivers
linked in, as OpenShell builds its release binaries (in the flake's dev shell, with its cross
toolchains) for x86_64 and aarch64 Linux; the macOS `openshelld` has the Docker and Podman drivers
only, as the VM driver is not built for macOS in CI. It then runs OpenShell's conformance
suite and this repository's driver suites on OpenShell's tmachine, with `openshelld` as the gateway,
and the conformance suite against the VM driver on the runner, which has KVM.

The VM driver embeds `umoci` from the flake's hash-pinned `vm-runtime` release; libkrun is linked
through Cargo. It embeds neither the guest kernel nor `openshell-sandbox`: it boots the file
`kernel_path` names and installs the one `sandbox_runtime_path` names. The VM conformance job takes
the sandbox binary from OpenShell's bundle and the kernel from the `vm-kernel` image of the flake's
sandbox-kernels input.

Nothing from OpenShell is built here. Its CLI, the runtime images and
`openshell-conformance` come from OpenShell's published test-inputs bundle
(`ghcr.io/ai-openshell/openshell/test-inputs:<sha>`, which does not expire). The tmachine
environments the suites run in are defined in this repository's flake with OpenShell's tmachine
module, from the flake's `openshell` input at the same commit; see
[tmachine environments](CONTRIBUTING.md#tmachine-environments). Driver Build and Test reads that
commit from `flake.lock`. See [OpenShell versions](CONTRIBUTING.md#openshell-versions).
