# desktop

The OpenShell desktop compute drivers: Docker, Podman and VM, with the code they share
(`openshell-container-runtime`) and the VM runtime build scripts. They were moved from
[ai-openshell/openshell](https://github.com/ai-openshell/openshell) with their history, from the
v0.1.11 release; `hack/migration/FREEZE` records the commit.

The `openshelld` daemon runs the compiled drivers in process. Configure them in
`gateway.toml` under `[openshell.drivers.docker]`, `[openshell.drivers.podman]`
and `[openshell.drivers.vm]`. Set `compute_driver` in `[openshell.gateway]` to
select one, or omit it for automatic detection.

For a system service, pass `--config /etc/openshell/gateway.toml` to `openshelld`.
Validate the file and its `gateway.d` fragments with
`openshelld config preflight --config /etc/openshell/gateway.toml`.

Set `sandbox_bin_path` in each driver table you intend to use. It must point to
the static Linux `openshell-sandbox` binary on the host. The Nix development
shell exposes the pinned path as `$OPENSHELL_SANDBOX_BIN_PATH`. Copy its value
into the TOML file. The daemon ignores this environment variable.

Docker and Podman use `socket_path` when set. Omit it to discover the local
engine automatically. Set `supervisor_image` in the driver table to change
the image selected at build time.

The platform crates are pinned to one OpenShell commit in the root `Cargo.toml`.

```sh
cargo build --workspace
cargo test --workspace
```

The VM driver's tests build ext4 images and need `mke2fs` (e2fsprogs 1.43 or newer).

## CI

`ci.yml` checks the license headers, runs `cargo fmt`, `cargo clippy` and `cargo test`, and lints the
workflows. `driver-build-test.yml` builds the Docker and Podman drivers as OpenShell builds its release
binaries (in the flake's dev shell, with its cross toolchains) for x86_64 and aarch64 Linux and for
aarch64 macOS. It runs OpenShell's conformance suite on tmachine with the
Docker and Podman drivers linked into `openshelld`, installed as the gateway.

Nothing from OpenShell is built here. The runtime images and
`openshell-conformance` come from OpenShell's published test-inputs bundle
(`ghcr.io/ai-openshell/openshell/test-inputs:<sha>`, which does not expire), and tmachine is checked
out at the same commit. That commit is the one the drivers build against, read from `Cargo.toml` by
`hack/openshell-rev.sh`; see [OpenShell versions](CONTRIBUTING.md#openshell-versions).
