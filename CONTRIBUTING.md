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
| `nix flake check` | Check Nix formatting and the OpenShell pins |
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

The [OpenShell Pin Bump workflow](.github/workflows/openshell-bump.yml) checks for new tags
every six hours. To request a bump manually, run it on `main` with a release or prerelease tag.
The default, `latest`, selects the highest version, including prereleases. The workflow checks
that the test-inputs bundle is available before opening a pull request. Scheduled runs skip a
revision whose bump pull request was closed; a manual run proposes it again. The workflow posts to
the same Slack channel as OpenShell's release workflows when it opens a bump or fails.

To update locally, choose a tag with a published test-inputs bundle and run these commands
from the repository root. Replace the example tag with the one you want.

```shell
tag=v0.1.14-pre.6
nix flake update openshell \
  --override-input openshell "github:ai-openshell/openshell/$tag" \
  --output-lock-file flake.lock
nix run .#bump-openshell
nix flake check --no-update-lock-file
```

Include `flake.lock` and the updated Cargo lockfiles in the same pull request. Leave
`flake.nix` unchanged. A plain `nix flake update` can select an unreleased commit from
OpenShell's default branch.

Driver Build and Test has no override: to try another OpenShell revision, open a pull request that
moves the pin, so the gateway, tmachine, the test runner and the test inputs always come from the
same commit.

## tmachine environments

The suites run in tmachine VMs. `nix/tmachine.nix` uses OpenShell's tmachine flake-parts module
(`inputs.openshell.flakeModules.tmachine`; see "Using tmachine from another repository" in
OpenShell's `tests/tmachine/README.md`) to define every environment `tests/suites/ci-matrix.yaml`
names: OpenShell's bases and the features OpenShell also uses (`additional-ca`) by name, and the
features only this repository uses from `nix/features/` (`cdi`, `driver-config`,
`podman-userns`). The installer (`binaries`, which installs openshelld as the gateway with the
drivers built in) and the testsuites are OpenShell's too. The module exposes the environments as
`legacyPackages.<system>.tmachine-envs` and the wrappers as `packages.<system>.tmachine`,
`openshell-test-runner` (with the guest's Rust toolchain, for building the driver and feature
suites' bundles), `openshell-test-runner-prebuilt` and `openshell-test-matrix`.

The bases' distro and package-manager layers come from OpenShell's Cachix: OpenShell's CI boots
each base and pushes them. Features are small file layers, built locally, as is each environment's
disk. Keep a feature in `nix/features/` when only this repository's suites use it,
built with OpenShell's `tmachineLib` (`inputs.openshell.lib.<system>.tmachine.tmachineLib`); a
feature that needs a package changes a base's package-manager layer, which belongs in OpenShell.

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

### Porting an open core pull request

`hack/migration/port-pr.sh <core-pr-number>` ports an open `ai-openshell/openshell` pull request
that touches the moved paths into a `port-core-<n>` branch, keeping each commit's author and
sign-off. It needs `git`, `gh` and `jq`, and runs from the root of a clean clone. By default it only
applies the patches and prints the pull request body: it never builds or tests, because that would
run the pull request's code with your access. Review the branch, then run the printed `--continue`
command from the trusted copy, adding `--check` to run fmt, clippy and the tests, and `--push` to
open the draft pull request. It refuses a pull request that contains merge commits. The offline
test, `hack/migration/port-pr-test.sh`, runs as part of `mise run workflows:check`.
