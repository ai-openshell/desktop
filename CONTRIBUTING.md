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
`hack/openshell-rev.sh` prints that revision. Driver Build and Test uses it for tmachine, the
gateway, the conformance suite and the published `ghcr.io/ai-openshell/openshell/test-inputs:<sha>`
bundle.

To move the pin, choose a tag with a published test-inputs bundle and update `openshell.url` in
`flake.nix`. Run `nix run .#bump-openshell` and then `nix flake check`. Include `flake.nix`,
`flake.lock` and the updated Cargo lockfiles in the same pull request.

A manual run of Driver Build and Test can override the commit (`openshell-rev`) and the bundle
(`openshell-test-inputs`) to try another gateway, tmachine and test runner without moving the pin.
The driver suites still build against the pinned testkit.

### Legacy OpenShell Pin Bump workflow

The manual bump workflow still expects revisions in Cargo manifests. Use the Nix command above
until the automation supports the flake input.

Setup of the workflow, once, by a repository admin:

1. A GitHub App owned by `ai-openshell`, without a webhook, with the repository permissions
   Contents and Pull requests (read and write) only, installed on this repository only.
2. The environment `openshell-bump`, deployable from `main` only, with the App's client ID and
   private key as the secrets `OPENSHELL_BUMP_CLIENT_ID` and `OPENSHELL_BUMP_PRIVATE_KEY`.
3. Read access to the test-inputs package: the package grants this repository access, or the
   `OPENSHELL_ARTIFACTS_TOKEN` secret has `read:packages`.
4. A first run with `dry-run` checked.

## History

The drivers were imported from `ai-openshell/openshell` with their history. `hack/migration/FREEZE`
records the commit, and `hack/migration/` has the scripts that extracted and verified it.
