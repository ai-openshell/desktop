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
| `nix run .#update` | Refresh sandbox-kernels, sync Cargo lockfiles and check the flake |

## Documentation

The driver documentation lives in [`docs/`](docs/) as a native `docset.yml` docset that
[ai-openshell/website](https://github.com/ai-openshell/website) publishes. Write pages as MDX with
`title`, `sidebar-title` and `description` front matter and the SPDX license lines, and list each page
in `docs/docset.yml`. Link to core pages with `core://<path>` and to pages in this docset with
root-relative links such as `/drivers/docker`. Follow the style guide in
[`docs/CONTRIBUTING.mdx`](https://github.com/ai-openshell/openshell/blob/main/docs/CONTRIBUTING.mdx).

## Commits and pull requests

- Use [Conventional Commits](https://www.conventionalcommits.org/):
  `<type>(<scope>): <description>`.
- Sign off every commit (`git commit --signoff`) for the [Developer Certificate
  of Origin](https://developercertificate.org/).
- Every change goes through a pull request with an approval from a code owner
  who did not push last.

The `OpenShell / Checks` and `OpenShell / Driver Build and Test` jobs report the
combined results of their workflows. Their names must match the required checks
in the `main` ruleset. Both workflows run on pull requests and merge groups so
the merge queue validates the combined candidate before merging.

## OpenShell versions

The `openshell` input in `flake.lock` pins the revision used by the drivers and test workspaces.
Driver Build and Test reads that revision directly from the lockfile for tmachine, the
gateway, the conformance suite and the published `ghcr.io/ai-openshell/openshell/test-inputs:<sha>`
bundle.

The [OpenShell Pin Bump workflow](.github/workflows/openshell-bump.yml) checks for new tags
every six hours. To request a bump manually, run it on `main` with a release or prerelease tag.
The default, `latest`, selects the highest version, including prereleases. The workflow checks
that the test-inputs bundle is available before opening a pull request. Scheduled runs skip a
tag whose bump pull request was closed. A manual run can propose it again. The workflow posts to
the same Slack channel as OpenShell's release workflows when it opens a bump or fails.

To update locally, change the tag in `openshell.url` in `flake.nix` to a release with a
published test-inputs bundle. Then run the following from the repository root.

```shell
nix flake update openshell
nix run .#update
```

The update command also refreshes `sandbox-kernels` from its main branch.
Include `flake.nix`, `flake.lock` and any changed Cargo lockfiles in the same pull request.
A stable release can share a commit with a prerelease. In that case the tag changes in
both Nix files and the Cargo lockfiles stay unchanged.

Driver Build and Test has no override: to try another OpenShell revision, open a pull request that
moves the pin, so the gateway, tmachine, the test runner and the test inputs always come from the
same commit.

## Desktop releases

When a push to `main` changes the OpenShell tag in `flake.lock`, the
[Tag Desktop workflow](.github/workflows/tag-desktop.yml) reads `openshellTag` from the
flake before and after the push and tags the pushed Desktop commit with the new version.
This includes promotions from prerelease to stable at the same OpenShell revision.

For an independent Desktop release, run **Tag Desktop** on `main` and enter an unused
`vX.Y.Z` or `vX.Y.Z-pre.N` tag. This leaves the OpenShell pin unchanged.

The workflow creates unsigned annotated Git tags. Multiple tags can point to one commit.
Rerunning a successful run is safe. If the tag already points elsewhere, the workflow
fails and leaves it in place.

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
