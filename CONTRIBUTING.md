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
`openshell-driver-launch` and others) at one `ai-openshell/openshell` commit. It is the `rev` of the
OpenShell git dependencies, which must be a full commit SHA, in:

- the root `Cargo.toml`, and its `Cargo.lock`;
- every `Cargo.toml` under `tests/` (the workspace roots and members such as
  `tests/suites/drivers/podman/userns`) and the `Cargo.lock` of each test workspace
  (`tests/suites/drivers/*` and `tests/testkit`).

`hack/openshell-rev.sh` finds them from the tracked files, so a new workspace needs no list to update.

Nothing else holds the commit. The Driver Build and Test workflow reads it with
`hack/openshell-rev.sh` and uses it for tmachine, the gateway and the conformance suite, and for
OpenShell's published test-inputs bundle (`ghcr.io/ai-openshell/openshell/test-inputs:<sha>`). The
`OpenShell pins` check in `ci.yml` fails unless every manifest and lockfile names the same commit.
`mise run openshell:rev` prints it.

To update it:

1. Pick the commit, preferably a release tag's. It needs a published test-inputs bundle; if there is
   none, the workflow fails rather than building OpenShell here, so ask for one in OpenShell.
2. Run `hack/openshell-rev.sh bump <sha>` with the full commit SHA. It sets `rev` on every OpenShell
   git dependency in every `Cargo.toml` and lets cargo re-resolve every `Cargo.lock` (it needs
   network access), then checks that the pins agree.
3. Run `mise run ci`, and open the pull request: the conformance suite and the driver suites then
   run against the new commit.

A manual run of Driver Build and Test can override the commit (`openshell-rev`) and the bundle
(`openshell-test-inputs`) to try another gateway, tmachine and test runner without moving the pin.
The override doesn't reach the suites, which still build against the testkit at the pinned commit;
to test them against another commit, move the pin.

## History

The drivers were imported from `ai-openshell/openshell` with their history. `hack/migration/FREEZE`
records the commit, and `hack/migration/` has the scripts that extracted and verified it.
