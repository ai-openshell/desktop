# openshell-driver-podman

The Podman compute driver runs as a subprocess of the gateway and uses the native libpod
REST API over a Unix socket. Each sandbox has two independent containers:

- `openshell-sandbox` owns the agent process in the workload container.
- `openshell-supervisor` evaluates policy, holds gateway credentials, and
  proxies approved egress in a separate companion container.

New containers dial the supervisor over a separate private Unix socket volume
at `/.openshell/channel/control/control.sock`; workload networking remains
`none`. The supervisor's bootstrap-key mount stays read-only. Restart metadata
records the direction, with missing metadata retaining the legacy runtime
listener. Deploy matching supervisor and sandbox runtime binaries for new
containers.

The driver provisions placement, identity, credentials, transport, and lifecycle.
The shared isolation interface supplies exec, attach, signal, terminate, binary
identity, DNS, TCP, and loopback-forwarding semantics.

## Runtime posture

Caller driver config is disabled by default. Existing volumes require
administrator-controlled approval labels; bind and supplemental image mounts
are denied under enforcement. Private-volume names alone do not prove
ownership. GPU devices are temporarily exempt. Admission runs before launch,
restart, and periodically for running workloads.
See [resource admission configuration](../../docs/how-it-works/gateways/configuration.mdx#external-resource-admission).

| Property | Workload | Supervisor |
|---|---|---|
| UID/GID | Pinned non-root workload identity | Same mapped identity |
| Capabilities | Drop all; add none | Drop all; add none |
| Seccomp | Runtime default plus sandbox-installed filters | Runtime default |
| Network | `none`; loopback only | Podman host network |
| Gateway JWT and upstream credentials | Never mounted | Podman secrets |
| User volumes and CDI devices | Workload only | Never mounted |
| Channel | Private named volume, writable | Same volume, read-only |

Podman creates the namespaces and volume ownership before the workload runs.
Rootless operation uses the operator's Podman service and subordinate-ID
configuration; it does not require adding capabilities to either container.
The supervisor joins the workload's **user namespace only** to preserve UID/GID
mapping for shared-volume access. PID, mount, and network namespaces remain
separate. The channel volume uses shared SELinux relabeling (`:z`).

Before starting either container, the driver uploads volume-relative archives
directly to the channel and workspace volume destinations. A rootfs upload on a
stopped Podman container does not populate nested named volumes. Restart restores
only the channel bootstrap into the existing channel volume, preserving the
workspace. The workload starts before the supervisor so its user namespace exists
when the supervisor joins it; a stopped supervisor resolves that namespace again
on its next start. The driver creates the managed workspace volume owned by
the workload's final UID and GID, so the workload never starts as root. Custom
image workspaces have no workspace volume or upload.

The runtime must pass the sandbox's unprivileged enforcement probe, including
nested seccomp notification and Landlock. Unsupported runtime defaults fail
closed; do not switch to an unconfined profile or add capabilities.

## Protected channel and network enforcement

```text
agent -> openshell-sandbox === authenticated gRPC / private UDS === supervisor -> network
         network=none           TCP, DNS, control streams         policy + gateway JWT
```

The workload has no external interface or published port. Seccomp socket
mediation carries TCP and DNS through one authenticated gRPC connection.
DNS remains supervisor-mediated; general UDP is unsupported. The driver sets
`net.ipv4.ip_unprivileged_port_start=0` in the isolated workload network
namespace so the sandbox's loopback DNS relay can bind port 53 without a
capability. No nftables or nested network namespace setup runs in the sandbox.

The channel contains the sandbox bootstrap and sandbox-side TLS identity only.
Supervisor private keys and the runtime descriptor stay in the supervisor's private filesystem.
Landlock denies agent access to the top-level `/.openshell` control hierarchy.
The driver verifies Podman's reported `network=none` fence before launch and
restart. Host networking applies to the supervisor, not the agent.

Gateway sessions use the sandbox JWT and optional server-authenticated TLS.
Only the gateway CA is delivered to the supervisor; user client certificates
and private keys are not mounted into either container. The sandbox/supervisor channel always uses its separate, per-sandbox
mutual TLS material. These are distinct authentication relationships.

## Identity and trusted binaries

Both workload and supervisor images are pinned by immutable image ID. The
driver reads account files from a stopped workload-image container; it never
executes the image to resolve an account. Policy identity fields override OCI
`USER` independently. Named users/groups resolve against that image, including
supplementary groups. Root and unresolved identities fail before provisioning.
Images must not prepopulate the reserved `/.openshell` hierarchy; this prevents
image-controlled symlinks from aliasing private control state into user mounts.

Set `sandbox_runtime_path` to the host path of the static Linux
`openshell-sandbox` binary, or set `sandbox_runtime_image` to an OCI image
that holds it. One of the two is required. Use the same OpenShell release or
commit as the gateway and supervisor. The driver checks the ELF header only and
cannot detect a version mismatch.

Pass `--sandbox-runtime-path` when running the standalone driver.
Restart the driver after replacing the file.

### Fetching the binary from an image

`sandbox_runtime_image` is used only when `sandbox_runtime_path` is unset. The
driver fetches the binary from the registry at startup, without a container
runtime. The key comes only from the driver table, the standalone
`--sandbox-runtime-image` flag or the gateway `image_overrides`. The
`OPENSHELL_SANDBOX_RUNTIME_IMAGE` environment variable is not read.

- The image must have exactly one layer (gzip, zstd or plain tar) holding
  exactly one file, the static Linux ELF binary. A layer with any other entry is
  rejected. Both the compressed layer and the unpacked archive are limited to
  256 MiB.
- The binary is cached at
  `xdg_data_dir()/openshell/podman-sandbox-image/sha256-<digest>/openshell-sandbox`,
  keyed by layer digest. The cache is trusted like any file in your data
  directory: a cache hit checks the ELF magic only and does not hash the file
  again.
- Every start makes one manifest request to learn the layer digest, even with a
  warm cache. The registry must be reachable, and a digest-pinned reference does
  not avoid the request.
- Pin the image by digest (`registry/name@sha256:...`). A tag trusts the
  registry and TLS to return the image you meant. The connection to the
  registry uses HTTPS.
- `sandbox_runtime_image` needs a registry that serves HTTPS. A plain-HTTP
  registry, such as an unsecured `localhost:5000`, is not supported. The image
  is fetched from a registry, so an image that exists only in the local Docker
  or Podman image store is not found.
- Each registry request has a 10 s connect timeout and a 30 s read timeout. The
  manifest and layer requests are tried up to 3 times, waiting 500 ms and then
  1 s, on 5xx, 429, connection errors and timeouts. One attempt may take at most 180 s and the
  whole fetch at most 600 s. 401, 404, digest mismatches, the size limit and
  non-ELF layers fail at once.
- Registry metadata responses (manifests, image indexes, token responses and error bodies) are
  capped at 4 MiB each, whether or not the registry declares a length. A larger one fails at once.
- For a private registry set `OPENSHELL_REGISTRY_TOKEN` (and optionally
  `OPENSHELL_REGISTRY_USERNAME`, default `__token__`) and list the registry in
  `OPENSHELL_REGISTRY_HOSTS`, a comma-separated list of `host` or `host:port`
  values compared without regard to case. The credential is sent only to a
  listed registry; with no token, or a registry that is not listed, the pull is
  anonymous. oci-client 0.19 sends the credential only to the
  registry's own origin, Docker Hub's `auth.docker.io`, or a configured trusted
  token origin. This driver sets no trusted origins, so a registry whose token
  service is on another origin fails with an untrusted token realm error. List
  only registries you trust.

At startup the driver copies the binary into
`$XDG_DATA_HOME/openshell/podman-sandbox/`, keyed by its SHA-256.
It replaces a cached copy if its contents differ from the configured file.
Before each sandbox create, the driver checks the cached copy again. If host
cleanup removed or altered it, the driver restores it from the bytes it read at
startup, so a create does not fail on a missing mount source. Selecting new
binary contents still needs a driver restart. A binary fetched from
`sandbox_runtime_image` is cached under `podman-sandbox-image` instead, so the
two directories are separate; the copy in `podman-sandbox/` is made from
whichever file the driver ends up using.

Workloads mount that copy read-only so SELinux relabeling leaves the
configured file untouched.

`supervisor_image` supplies `/openshell-supervisor` in the companion container.
Image and request environment variables apply only to agent children.

## OCI working directory

OpenShell reads `WORKDIR` from the workload image. If it is unset, `/`, or
`/sandbox`, OpenShell uses its managed `/sandbox` workspace volume. A custom
path must be absolute and normalized, and cannot overlap `/proc`, `/sys`,
`/dev`, OpenShell-reserved paths, or the workload's private control and CA
mounts. Image volumes and driver mounts cannot cover it; mounts nested below it
remain valid.

A custom path stays in the image's container filesystem with its ownership and
permissions. The workload starts as the final non-root user, which must be able
to reach and write the directory. Agent commands use the path as their working
directory.

Custom workspace contents survive stop/start of the same workload container,
but are removed with that container. They do not live in a managed named volume
and are not copied to a replacement container.

## Lifecycle and readiness

Create builds both stopped containers and stages the private archives before
starting either container. The sandbox does not execute the agent until the
supervisor authenticates and confirms the common boundary contract. Failed
creation removes only containers created by that attempt, then cleans up
driver-owned volumes and secrets.

Stop retains both containers, workspace, channel, and secrets. Start restores
the consumed sandbox bootstrap from a copy in the supervisor's private
filesystem, verifies the fence, and starts the same pair. A failed supervisor
start stops the workload. Delete removes the companion first, then the workload,
channel, workspace, and driver-owned secrets. User-owned volumes are retained.
Delete keeps a channel, control, or workspace volume whose
`openshell.ai/sandbox-id` label is missing or names another sandbox, and logs a
warning.

Only workload containers appear in sandbox list/watch results. Readiness uses
the supervisor's private health socket; there is no shell, legacy marker, or
TCP-listener shortcut. Watch reconciliation and supervisor exit/removal events
stop a running workload whose companion is unavailable. The gateway also
requires the authenticated supervisor session before publishing Ready.

## Mounts, GPUs, and configuration

User `bind`, `volume`, `tmpfs`, and `image` mounts and CDI GPU selection remain
native Podman features and apply only to the workload. Bind mounts require the
operator's `enable_bind_mounts` opt-in and disabled label admission. Supplemental
image mounts also require disabled admission. Driver JSON requires
`allow_driver_config = true`. Reserved control paths and the workspace
root cannot be replaced. User-owned volumes are never created or deleted.

See [gateway configuration](../../docs/how-it-works/gateways/configuration.mdx) for
operator settings and [NETWORKING.md](NETWORKING.md) for supervisor networking.
The supervisor uses Podman's host network and owns the upstream proxy settings.
Omit `health_check_interval_secs` to disable Podman's periodic health command.
Explicit zero is invalid. OpenShell still gates readiness on the supervisor's
authenticated health signal.

Gateway OTLP configuration continues to export compute-driver spans under the
`openshell-driver-podman` service, preserving gateway trace context.
When `[openshell.gateway.otlp.agent]` is enabled, the driver sets
`OPENSHELL_OTLP_AGENT_ENDPOINT` on the supervisor container, plus
`OPENSHELL_OTLP_AGENT_PROTOCOL` for a non-gRPC collector, which starts the
agent trace relay. On Podman Machine it rewrites a loopback agent endpoint to
the desktop host, as it does for the supervisor's trace endpoint.

## Launched mode

```text
openshell-driver-podman serve --bind-socket <path> --expected-peer-pid <pid> --log-level <level>   < table.toml
openshell-driver-podman preflight                                                                  < table.toml
```

The gateway passes the `[openshell.drivers.podman]` table on stdin and gateway metadata in a `Configure` call (`proto/driver_launch.proto`). `settings_from_table` in `src/config.rs` is the only place the table is parsed and validated.

`serve` resolves the Podman socket from `OPENSHELL_PODMAN_SOCKET`, `socket_path`, or discovery, and pings it before it binds. The ping gets 20 seconds, so the gateway, which waits 30 seconds for a driver to start, receives the report instead of killing the driver. It exits 69 when Podman is not reachable and 78 when the table is invalid. Until `Configure` succeeds, `ComputeDriver` calls return `UNAVAILABLE` and the driver creates no networks, volumes, or secrets. `preflight` validates the table without contacting Podman.

The gateway port and name, supervisor image override, and OTLP settings come from `Configure`. The supervisor image override takes precedence over the table. The gateway supplies `gateway_port` and the CA, so the table rejects `gateway_port`, `guest_tls_ca` and the admission keys (`allow_driver_config`, `resource_admission`), which the gateway delivers in `Configure`. `grpc_endpoint` remains an optional override, and an `https://` endpoint needs the gateway CA.
