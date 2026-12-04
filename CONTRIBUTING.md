# Contributing to the OpenShell desktop drivers

## Setup

Install the Rust toolchain pinned in `rust-toolchain.toml` (rustup installs it on first use) and
[mise](https://mise.jdx.dev/) for the lint tools:

```shell
mise install --locked
```

The VM driver's tests build ext4 images and need `mke2fs` (e2fsprogs 1.43 or newer), for example
from `nix shell nixpkgs#e2fsprogs` or your package manager.

`mise tasks` lists every task. The ones you need most:

| Task | What it does |
|------|--------------|
| `mise run ci` | Everything the `ci` job runs: format check, clippy, tests |
| `mise run fmt` | Format the code |
| `mise run workflows:check` | Lint the GitHub workflows and the `hack/` scripts |

## Commits and pull requests

- Use [Conventional Commits](https://www.conventionalcommits.org/):
  `<type>(<scope>): <description>`.
- Sign off every commit (`git commit --signoff`) for the [Developer Certificate
  of Origin](https://developercertificate.org/).
- Every change goes through a pull request with an approval from a code owner
  who did not push last.

## OpenShell versions

The drivers build against OpenShell's platform crates (`openshell-core`, `openshell-driver-sdk`,
`openshell-driver-launch` and others) at one `ai-openshell/openshell` commit, set as the `rev` of
the git dependencies in the root `Cargo.toml`. Keep them on the same commit, and prefer a release
tag's commit.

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
