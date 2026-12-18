# Contributing to the OpenShell desktop drivers

## Setup

Install the Rust toolchain pinned in `rust-toolchain.toml` (rustup installs it on first use) and
[mise](https://mise.jdx.dev/) for the lint tools:

```shell
mise install --locked
```

The VM driver's tests build ext4 images and need `mke2fs` (e2fsprogs 1.43 or newer), for example
from `nix shell nixpkgs#e2fsprogs` or your package manager.

Use Nix with flakes enabled for the OpenShell pin and Nix formatting checks.

| Task | What it does |
|------|--------------|
| `mise run ci` | Check Rust formatting, run Clippy and test the workspace |
| `mise run fmt` | Format the code |
| `mise run workflows:check` | Lint the GitHub workflows and the `hack/` scripts |
| `nix flake check` | Check Nix formatting, the OpenShell pins and that the Cachix push filter matches OpenShell's |
| `nix run .#bump-openshell` | Sync the Cargo lockfiles with the OpenShell input |

## Commits and pull requests

- Use [Conventional Commits](https://www.conventionalcommits.org/):
  `<type>(<scope>): <description>`.
- Sign off every commit (`git commit --signoff`) for the [Developer Certificate
  of Origin](https://developercertificate.org/).
- Every change goes through a pull request with an approval from a code owner
  who did not push last.

## OpenShell versions

The `openshell` input in `flake.lock` pins the revision used by the drivers and test workspaces.
Driver Build and Test reads that revision directly from the lockfile for tmachine, the
gateway, the conformance suite and the published `ghcr.io/ai-openshell/openshell/test-inputs:<sha>`
bundle.

To move the pin, choose a tag with a published test-inputs bundle and update `openshell.url` in
`flake.nix`. Run `nix run .#bump-openshell` and then `nix flake check`. Include `flake.nix`,
`flake.lock` and the updated Cargo lockfiles in the same pull request.

Driver Build and Test has no override: to try another OpenShell revision, open a pull request that
moves the pin, so the gateway, tmachine, the test runner and the test inputs always come from the
same commit.

## tmachine environments

The suites run in tmachine VMs. `nix/tmachine.nix` uses OpenShell's tmachine flake-parts module
(`inputs.openshell.flakeModules.tmachine`; see "Using tmachine from another repository" in
OpenShell's `tests/tmachine/README.md`) to define every environment `tests/suites/ci-matrix.yaml`
names, from OpenShell's bases and features by name. The installer (`binaries`, which installs
openshelld as the gateway with the drivers built in) and the testsuites are OpenShell's too. The
module exposes the environments as `legacyPackages.<system>.tmachine-envs` and the wrappers as
`packages.<system>.tmachine`, `openshell-test-runner` (with the guest's Rust toolchain, for building
the driver suites' bundles), `openshell-test-runner-prebuilt` and `openshell-test-matrix`.

Each environment is OpenShell's derivation, so its layers come from OpenShell's Cachix; only the
disk is assembled locally. Keep it that way: an environment of OpenShell's that also exists here
must have the same derivation, which you can check with

```shell
nix eval --raw .#tmachine-envs.<environment>.drvPath
nix eval --raw github:ai-openshell/openshell/<pinned commit>#tmachine-envs.<environment>.drvPath
```

To run a suite locally, stage the inputs under `artifacts/` (or point `TMACHINE_ARTIFACTS` at them)
as `prepare-inputs` in `driver-build-test.yml` does, then, for example:

```shell
nix run .#tmachine -- test ubuntu-docker-rootful-additional-ca none boot
nix run .#openshell-test-runner -- run --matrix tests/suites/ci-matrix.yaml \
  --suite drivers/docker --environment ubuntu-docker-rootful-additional-ca \
  --installer binaries
```

## History

The drivers were imported from `ai-openshell/openshell` with their history. `hack/migration/FREEZE`
records the commit, and `hack/migration/` has the scripts that extracted and verified it.
