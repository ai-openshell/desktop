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
| `mise run openshell:bump -- <sha>` | Move the OpenShell pin (see OpenShell versions) |

## Local gateway development

Start Podman Machine or Docker Desktop, then run:

```shell
mise gateway
```

The task prefers a reachable Podman service, then Docker. Use `mise gateway:podman`
or `mise gateway:docker` to select one explicitly. VM development is not included.
Run `mise install` first to install uv; uv supplies Python 3.11 for the launcher.
The core image build tasks have their own prerequisites; install those with
`mise install` in the selected core checkout.

By default, the task fetches desktop's pinned core revision into `target/dev-gateway/core/`.
To develop against a local core checkout, including uncommitted changes:

```shell
OPENSHELL_SOURCE=~/Projects/nvidia/OpenShell3 mise gateway
```

For a persistent per-checkout setting, add this to an untracked `mise.local.toml`:

```toml
[env]
OPENSHELL_SOURCE = "{{ env.OPENSHELL_SOURCE | default(value='/absolute/path/to/openshell') }}"
```

The launcher builds the selected driver from desktop and the gateway and CLI from core.
The driver retains desktop's pinned SDK dependencies, so a newer core checkout's Rust API
changes do not prevent gateway development. Both source trees' working changes are included.

To test shared core libraries or SDK changes in the driver too, use
`OPENSHELL_LOCAL_SDK=1 OPENSHELL_SOURCE=/path/to/core mise gateway`.
This replaces core Git dependencies with local paths in an isolated driver workspace under
`target/dev-gateway/`; desktop's source manifests, lockfiles and pins stay unchanged.
This mode requires compatible Rust APIs; Cargo reports API mismatches as build failures.

Each run refreshes the supervisor and sandbox images through core's mise tasks. To reuse
images already present in the selected runtime, set `OPENSHELL_SUPERVISOR_IMAGE` and
`OPENSHELL_SANDBOX_RUNTIME_IMAGE` to their full image references. Overridden images are
inspected locally and are not rebuilt or pulled.
The launcher also ensures the workload image matches the runtime's native architecture,
pulling that platform when the local image is missing or has another architecture.
With `OPENSHELL_SANDBOX_IMAGE_PULL_POLICY=never`, preload a native workload image.

The gateway runs in the foreground on loopback port 18080, using plaintext and allowing
unauthenticated local users. Both runtimes use IPv4 loopback by default. After the health check
succeeds, the launcher registers and selects it for the CLI. Use the CLI binary printed
at startup to test core CLI changes. Ctrl-C stops the gateway.

State, signing keys, the database and generated config are kept under
`target/dev-gateway/<core-path-id>/<driver>/`. Image tags and the default gateway name also
include the core path ID, so different core checkouts use separate state. Set
`OPENSHELL_SERVER_PORT` to run them on different ports. `OPENSHELL_GATEWAY_NAME`,
`OPENSHELL_BIND_ADDRESS` (loopback only), `OPENSHELL_SANDBOX_IMAGE`,
`OPENSHELL_GRPC_ENDPOINT` and `OPENSHELL_LOG_LEVEL` override the corresponding dev settings.
The generated gateway process uses this dev config rather than inherited gateway environment
settings. Runtime image overrides, workload image/pull policy, proxy URL/bypass/auth-file
settings and `OPENSHELL_DEV_OTLP_ENDPOINT` are written into that config explicitly.

Run the launcher's offline checks with:

```shell
mise gateway:test
```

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

To update it, pick a commit of OpenShell's main, preferably a release tag's, that has a published
test-inputs bundle (if there is none, ask for one in OpenShell). Then run the **OpenShell Pin
Bump** workflow with its full SHA, which opens the pull request, or locally run
`mise run openshell:bump -- <sha>` and `mise run ci` and open it yourself. Reading the bundle needs
`read:packages` (`GHCR_TOKEN`, or your `gh` login); the script exits 3 when there is no bundle and 4
when the token can't read it.

Setup of the workflow, once, by a repository admin:

1. A GitHub App owned by `ai-openshell`, without a webhook, with the repository permissions
   Contents and Pull requests (read and write) only, installed on this repository only.
2. The environment `openshell-bump`, deployable from `main` only, with the App's client ID and
   private key as the secrets `OPENSHELL_BUMP_CLIENT_ID` and `OPENSHELL_BUMP_PRIVATE_KEY`.
3. Read access to the test-inputs package: the package grants this repository access, or the
   `OPENSHELL_ARTIFACTS_TOKEN` secret has `read:packages`.
4. A first run with `dry-run` checked.

A manual run of Driver Build and Test can override the commit (`openshell-rev`) and the bundle
(`openshell-test-inputs`) to try another gateway, tmachine and test runner without moving the pin.
The override doesn't reach the suites, which still build against the testkit at the pinned commit;
to test them against another commit, move the pin.

## History

The drivers were imported from `ai-openshell/openshell` with their history. `hack/migration/FREEZE`
records the commit, and `hack/migration/` has the scripts that extracted and verified it.
