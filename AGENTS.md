# Agent Instructions

The OpenShell desktop compute drivers (Docker, Podman and VM) and the code they share. See
[CONTRIBUTING.md](CONTRIBUTING.md) for tasks and how the repository relates to
`ai-openshell/openshell`.

## Commands

- `mise run ci` runs format check, clippy (`-D warnings`) and the tests.
- `cargo test --workspace` needs `mke2fs` (e2fsprogs 1.43 or newer) for the VM driver's tests.
- `mise run workflows:check` lints the GitHub workflows and the `hack/` scripts.
- `nix flake check` checks Nix formatting and the OpenShell pins.

## Code conventions

- To change the OpenShell pin, update `openshell.url` in `flake.nix` and run
  `nix run .#bump-openshell`. Keep the root and test workspace lockfiles in sync with `flake.lock`.
- `openshell-container-runtime` holds code shared by the drivers; code the gateway or supervisor
  also uses belongs in `ai-openshell/openshell`.
- Every source file carries the SPDX license header; CI checks it.
- `hack/migration/port-pr.sh` ports a core pull request and needs `jq`. It runs no cargo command
  unless asked with `--continue --check` after the branch has been reviewed, so do not add `--check`
  on a first run. `hack/migration/port-pr-test.sh` is its offline test.

## Commits

- Use Conventional Commits and sign off every commit (`--signoff`).
- Never mention Claude or any AI agent in commits, pull request descriptions, or issues (no author
  attribution, no Co-Authored-By, no "Generated with" footers).
