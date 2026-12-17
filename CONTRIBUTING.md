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

To move the pin, choose a tag with a published test-inputs bundle and update `openshell.url` in
`flake.nix`. Run `nix run .#bump-openshell` and then `nix flake check`. Include `flake.nix`,
`flake.lock` and the updated Cargo lockfiles in the same pull request.

A manual run of Driver Build and Test can override the commit (`openshell-rev`) and the bundle
(`openshell-test-inputs`) to try another gateway, tmachine and test runner without moving the pin.
The driver suites still build against the pinned testkit.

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
