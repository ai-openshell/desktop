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
| `mise run workflows:check` | Lint the GitHub workflows and the `hack/` scripts, and test the pin bump scripts |
| `mise run openshell:bump -- <sha>` | Move the OpenShell pin (see OpenShell versions) |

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

Nothing else holds the commit. The Driver Build and Test workflow reads it with
`hack/openshell-rev.sh` and uses it for tmachine, the gateway and the conformance suite, and for
OpenShell's published test-inputs bundle (`ghcr.io/ai-openshell/openshell/test-inputs:<sha>`). The
`OpenShell pins` check in `ci.yml` fails unless every manifest and lockfile names the same commit.
`mise run openshell:rev` prints it.

To update it, pick the commit: a commit of OpenShell's main, preferably a release tag's. It needs a
published test-inputs bundle; if there is none, the workflow fails rather than building OpenShell
here, so ask for one in OpenShell. Then either run the **OpenShell Pin Bump** workflow (below) with
the full SHA, which opens the pull request, or do it locally:

```shell
mise run openshell:bump -- <sha>     # hack/openshell-bump.sh
mise run ci
```

`hack/openshell-bump.sh <sha>` checks that the test-inputs bundle exists, sets `rev` on every
OpenShell git dependency in each `Cargo.toml` listed above, runs `cargo update` for the OpenShell
packages only in the root and in each test workspace so that every `Cargo.lock` follows, and checks
the result with `hack/openshell-rev.sh`. It commits nothing. It reads the bundle with `GHCR_TOKEN`,
or else with your `gh` login, which needs `read:packages`; it exits 3 when there is no bundle for
the commit and 4 when the token can't read the package (`hack/openshell-test-inputs.sh <sha>` makes
that check alone). Open the pull request with the pin change only; the conformance suite and the
driver suites then run against the new commit.

### The OpenShell Pin Bump workflow

`.github/workflows/openshell-bump.yml` runs `hack/automation/open-openshell-bump-pr.sh` on a manual
dispatch from `main` with the input `sha`. It:

1. stops unless `ghcr.io/ai-openshell/openshell/test-inputs:<sha>` exists, with distinct errors for
   a missing bundle (exit 3) and a token that can't read it (exit 4), and unless the commit is on
   OpenShell's `main`;
2. stops, successfully, when `main` pins the commit already, when a pull request from
   `openshell-pin/<sha>` exists in any state (a closed one is never reopened), or when another open
   pull request has the short SHA and "OpenShell pin" in its title, such as one opened by hand;
3. builds branch `openshell-pin/<sha>` from the current `main` with `hack/openshell-bump.sh`,
   checks that the one commit changes only `Cargo.toml` and `Cargo.lock` files and that every pin
   is the commit, commits `build(deps): bump the OpenShell pin to <short sha>` with a sign-off,
   pushes the branch without force, and opens the pull request against `main`.

The pull request then runs the normal checks and needs a code owner's review like any other; the
workflow merges nothing and runs on no schedule. Running it again for the same commit is safe:
when an earlier run pushed the branch but failed to open the pull request, the next run checks the
branch is still exactly the pin bump and opens the pull request for it. A closed pull request is
final: the workflow doesn't propose that commit again, so reopen the pull request by hand if needed.

To try it without writing anything to GitHub, run it with `dry-run`, or locally (it reads GitHub
with your `gh` login and fetches `origin`):

```shell
mise run openshell:bump-pr -- <sha> --dry-run
```

`hack/automation/openshell-bump-test.sh` (part of `mise run workflows:check`) tests the three
scripts offline, with stubs for GHCR, GitHub and Cargo.

Setup, once, by a repository admin:

1. Create a GitHub App owned by the `ai-openshell` organization, with no webhook and these
   repository permissions only: **Contents: read and write**, **Pull requests: read and write**
   (Metadata: read is implied). Install it on `ai-openshell/desktop` only. The workflow asks for
   those two permissions alone when it mints a token.
2. Create the environment `openshell-bump` (Settings, Environments) with the deployment branch
   policy **Selected branches: `main`**, so a pushed branch can't change the workflow and mint a
   token. Add required reviewers too if a dispatch should wait for approval.
3. In that environment, add the secrets `OPENSHELL_BUMP_CLIENT_ID` (the App's client ID) and
   `OPENSHELL_BUMP_PRIVATE_KEY` (a private key of the App).
4. The test-inputs package must be readable: either `ai-openshell/openshell`'s
   `test-inputs` package grants this repository read access (then the workflow's `GITHUB_TOKEN`
   with `packages: read` is enough), or the repository secret `OPENSHELL_ARTIFACTS_TOKEN` that
   Driver Build and Test uses has `read:packages`.
5. Optionally, a ruleset on `openshell-pin/*` that lets only the App and maintainers create, update
   or delete those branches.
6. Check it with a `dry-run` dispatch, which mints the token, makes the commit and prints the pull
   request without pushing.

The commit is signed off as `<app-slug>[bot]`, which satisfies the DCO check. A push by the App,
unlike one with `GITHUB_TOKEN`, starts the pull request's workflows.

A manual run of Driver Build and Test can override the commit (`openshell-rev`) and the bundle
(`openshell-test-inputs`) to try another gateway, tmachine and test runner without moving the pin.
The override doesn't reach the suites, which still build against the testkit at the pinned commit;
to test them against another commit, move the pin.

## History

The drivers were imported from `ai-openshell/openshell` with their history. `hack/migration/FREEZE`
records the commit, and `hack/migration/` has the scripts that extracted and verified it.
