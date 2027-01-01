# openshell-driver-vm

> Status: Experimental. The VM compute driver is under active development.

The default `openshelld` build includes the libkrun-backed VM compute driver.
The driver can also run as a [standalone process](#launched-mode).
`openshell-supervisor` runs on the host, while `openshell-sandbox` runs as
capability-free PID 1 inside each microVM and applies guest-local isolation
over virtio-vsock.

New VM generations initiate the control connection to host CID 2 over vsock.
Libkrun forwards that guest connection to the supervisor's protected Unix
socket; QEMU uses a host vsock listener on a per-guest port and checks the guest
CID before TLS authentication. Existing protocol roles and authorization stay
unchanged. Running legacy generations retain their original descriptors;
newly booted generations require matching runtime and supervisor
binaries.

The driver links libkrun statically and boots a separate Linux kernel through
`krun_set_kernel`. It embeds umoci when built with the
[runtime artifacts](runtime/README.md). It embeds neither the host supervisor nor
the guest sandbox:
`sandbox_runtime_path` names the static Linux `openshell-sandbox` binary on the
host, and the driver installs that file in every bootstrap root disk.

Each sandbox boots from a cached immutable bootstrap ext4 root disk plus a per-sandbox writable overlay disk. When the requested sandbox image differs from the bootstrap image, the driver prepares a read-only image ext4 disk inside a bootstrap VM and mounts that unpacked rootfs as the sandbox lowerdir.

Guest init sets up missing `/dev/fd` and standard-stream links after attempting to mount procfs and devtmpfs. It preserves links to the matching `/proc/self/fd` paths and standard-stream links through absolute or relative `dev/fd` references such as `/dev/fd/0` and `fd/0`. These links refer to the process that opens them. Conflicting entries stop boot. If a missing link cannot be created, such as when `/dev` is read-only, guest init logs a warning and continues.

## How it fits together

Caller driver config is disabled by default, including upload workflows
encoded in driver JSON. GPU devices and their trusted VFIO plumbing are
temporarily exempt from approval labels; existing GPU selection validation
still applies. Private rootfs staging does not authorize arbitrary host paths.
In standalone mode, the gateway passes the driver table to the VM subprocess on stdin.
See [resource admission configuration](../../docs/how-it-works/gateways/configuration.mdx#external-resource-admission).

```mermaid
flowchart LR
    subgraph host["Host"]
        gateway["openshell-gateway<br/>(launcher)"]
        driver["openshell-driver-vm<br/>libkrun"]
        supervisor["openshell-supervisor<br/>host policy supervisor"]
        gateway <-->|"gRPC over a<br/>private UDS"| driver
        supervisor <-->|"authenticated gRPC<br/>policy + relay"| gateway
    end

    subgraph guest["Per-sandbox microVM"]
        init["openshell-sandbox vm-init"]
        sandbox["openshell-sandbox<br/>capability-free guest PID 1"]
        workload["sandbox workload"]
        init --> sandbox --> workload
    end

    driver -->|"CreateSandbox<br/>boots via libkrun"| guest
    supervisor <-->|"mutual TLS RFC 0012<br/>over virtio-vsock"| sandbox

    client["openshell-cli"] -->|"connect / exec / forward"| gateway
    client -->|"CreateSandbox / Watch"| gateway
```

The supervisor owns gateway credentials, admitted policy, provider resolution, middleware, the network proxy, and relay registration. The sandbox receives no gateway JWT. Each VM generation receives distinct sandbox and supervisor channel keys; the guest consumes and unlinks its private bootstrap files before launching the workload.

VM-specific RFC 0012 code under `src/isolation/` only chooses the vsock transport and binds immutable VM generation and image claims into the protected guest config and host descriptor. Lifecycle, authentication, process control, binary identity, forwarding, and streaming come from `openshell-isolation-interface` and `openshell-sandbox`.

## Building and starting the VM driver

From the repository root, stage the [runtime artifact](runtime/README.md)
in `target/vm-runtime-compressed/`. The guest sandbox is supplied separately:
set `sandbox_runtime_path` in the gateway configuration to the static Linux
`openshell-sandbox` binary, or `sandbox_runtime_image` to an OCI image that
holds it, before starting the VM driver. See
[Fetching the binary from an image](#fetching-the-binary-from-an-image).

```shell
nix develop
OPENSHELL_VM_RUNTIME_COMPRESSED_DIR="$PWD/target/vm-runtime-compressed" \
  cargo build --locked -p openshell-desktop -p openshell-driver-vm
```

On Linux, find the pinned kernel with the following commands.

```shell
nix build .#vm-kernel --out-link target/vm-kernel
realpath "target/vm-kernel/$(nix eval --raw .#vm-kernel.target)"
```

Use the printed path or the path to a compatible local
[guest kernel](runtime/README.md#guest-kernel) in `gateway.toml`.

```toml
[openshell]
version = 2

[openshell.drivers.vm]
kernel_path = "/path/to/bzImage"
sandbox_runtime_path = "/path/to/openshell-sandbox"
```

On macOS, sign the executable that launches the VM with the Hypervisor
entitlement. For the default desktop build, this is `openshelld`.

```shell
codesign --entitlements crates/openshell-driver-vm/entitlements.plist \
  --force -s - target/debug/openshelld
```

Start the gateway with its compiled-in VM driver.

```shell
target/debug/openshelld --config gateway.toml --compute-driver vm
```

For GPU passthrough, the QEMU backend also needs a kernel, VFIO support,
IOMMU, privileges for device binding and a compatible sandbox image.

## Gateway And Driver Configuration

Select the VM driver with `--compute-driver vm`, `OPENSHELL_COMPUTE_DRIVER=vm`, or `compute_driver = "vm"` in `[openshell.gateway]`. Configure VM-specific settings in `[openshell.drivers.vm]`.

| Configuration key | Default | Purpose |
|---|---|---|
| `grpc_endpoint` | empty | Required. URL the native host supervisor uses to reach the gateway. Host loopback such as `http://127.0.0.1:<port>` is valid. Legacy guest aliases are normalized to host loopback. This endpoint is never sent into the VM. |
| `state_dir` | `target/openshell-vm-driver` | Per-sandbox overlay disks, console logs, image cache, and the private `run/<random>/driver.sock` UDS, one directory per launch. Relative paths are resolved to absolute paths at driver startup. |
| `driver_dir` | unset | Deprecated in this table: set `driver_dir` in `[openshell.gateway]`. The directory is searched before the standard locations. |
| `default_image` | OpenShell base image | Sandbox image used when a create request omits one. |
| `bootstrap_image` | unset | VM runtime image used as the immutable bootstrap root disk. Falls back only to the operator-configured `default_image`; the driver refuses to start when both are empty. |
| `kernel_path` | unset | Local Linux kernel file required for libkrun. Detection checks readability and format. Restart the gateway to use a [replacement kernel](runtime/README.md#guest-kernel). |
| `kernel_image` | unset | OCI image holding the libkrun guest kernel, for example `quay.io/ai-openshell/sandbox-kernel@sha256:a82e2cdb6a3b3a2b75a4404a0020099405d989250456019bad494c7f619eeec8`. Used only when `kernel_path` is unset: the driver fetches the kernel when it starts and caches it by layer digest. Also `--kernel-image`. Pin it by digest. |
| `sandbox_runtime_image` | unset | OCI image holding the static Linux `openshell-sandbox` binary. Used only when `sandbox_runtime_path` is unset. The standalone driver accepts `--sandbox-runtime-image`. See [Fetching the binary from an image](#fetching-the-binary-from-an-image). |
| `sandbox_runtime_path` | unset | Required unless `sandbox_runtime_image` is set. Host path to the static Linux `openshell-sandbox` binary that runs as guest PID 1. The standalone driver accepts `--sandbox-runtime-path`. The driver refuses to start when neither is set, or when the path is unreadable or not a Linux ELF file, and gateway auto-detection then reports the driver as unavailable. The file is read each time a bootstrap root disk is prepared and its contents are part of the root disk cache key, so a replaced binary takes effect for the next sandbox. It is never looked up on `$PATH`. |
| `vcpus` | `2` | vCPUs per sandbox. |
| `mem_mib` | `2048` | Memory per sandbox, in MiB. |
| `overlay_disk_mib` | `4096` | Sparse writable overlay disk size per sandbox, in MiB. |
| `krun_log_level` | `1` | libkrun verbosity (0-5). |
| `guest_tls_ca` | unset | Historical key name for the host supervisor's gateway CA certificate. Required when `grpc_endpoint` uses `https://`; never copied into the guest. |
| `https_proxy` | unset | Corporate forward proxy (`http://host:port` or `https://host:port`) that host control chains policy-approved TLS CONNECT egress through. Host-loopback proxy URLs work because control runs on the gateway host. |
| `no_proxy` | unset | Comma-separated bypass list for the corporate proxy only. OpenShell policy evaluation still applies. |
| `proxy_auth_file` | unset | Gateway-host path to a validated `user:pass` credential file. Staged root-only into the per-sandbox overlay and removed with the sandbox; credentials never enter logs or process arguments. |
| `proxy_auth_allow_insecure` | unset | Required with `proxy_auth_file` against an `http://` proxy: acknowledges that Basic auth is cleartext on the connection to the proxy. |
| `proxy_connect_by_hostname` | unset | Send hostnames rather than validated IPs in CONNECT. Last resort for proxies whose ACLs reject IP CONNECT targets. |
| `proxy_ca_bundle` | unset | Gateway-host PEM CA bundle trusted for the corporate proxy and TLS-intercepted server certificates. The driver validates it and stages it at a fixed non-secret guest path in the protected overlay. Requires `https_proxy`. |
| `provider_spiffe_workload_api_tcp_endpoint` | unset | Explicit guest-reachable `tcp:IP:port` SPIFFE Workload API listener for provider token exchange. It requires `provider_spiffe_allow_guest_tcp = true`; a host UNIX socket is never silently exposed to a VM guest. |
| `enable_bind_mounts` | `false` | Allow per-sandbox `driver_config.vm.mounts` host directory shares (libkrun virtiofs only). The driver writes a `tag\ttarget\tmode` manifest to `/.openshell/mounts.manifest` in the overlay, and guest init mounts each share after `/sandbox` ownership fixups. Rejected while resource admission is enabled. |

The proxy settings are operator-owned and deployment-level: they are not accepted through `template.driver_config.vm`, and the driver passes them only to native host control. Every present-but-invalid value is fatal at gateway or sandbox startup rather than degrading to a direct dial.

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
  `<state_dir>/sandbox-binary/openshell/vm-sandbox/sha256-<digest>/openshell-sandbox`,
  keyed by layer digest, with its SHA-256 recorded in a `.sha256` file next to
  it. A cached binary is reused only when it is a regular file within the size
  limit, matches that recorded SHA-256 and passes the ELF check; anything else
  is downloaded again. The recorded hash catches corruption, not tampering: the
  state directory is still trusted.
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
  only registries you trust. This applies to both OCI fetches: the sandbox
  binary (`sandbox_runtime_image`) and the guest kernel (`kernel_image`).
- The same fetch code serves both. The sandbox image must hold exactly one
  file. The kernel image holds several, so the driver picks the member by name:
  `bzImage` on x86_64 or `Image` on aarch64, never `vmlinux`. Each file is
  checked (ELF magic, or the kernel header) before it is cached. A cached file
  is reused only when it is a regular file within the size limit and matches the
  SHA-256 recorded next to it; anything else is downloaded again.

See `openshelld --help` for the gateway flags.

## Verifying the gateway

With the CLI configured for the running gateway, use another terminal to verify it.

```shell
openshell status
openshell sandbox create --name demo --from <compatible-image>
openshell sandbox connect demo
```

First sandbox takes 10–30 seconds to boot (image fetch/prepare/cache + libkrun + guest init). If `--from` is omitted, the VM driver uses the gateway's configured default sandbox image. Without either `--from` or `--sandbox-image`, VM sandbox creation fails. Subsequent creates reuse the prepared image cache and create only a sparse per-sandbox `overlay.ext4` before boot.

`CreateSandbox` accepts the sandbox quickly and continues VM provisioning in the
background. The driver publishes platform events for image resolution, cache
hits/misses, layer pulls, rootfs preparation, overlay creation, and VM launcher
startup so the CLI can show progress through the existing sandbox watch stream.

The VM driver keeps two image caches. The bootstrap cache is a controlled
`rootfs.ext4` used to boot the guest init and OpenShell supervisor. The prepared
image cache is used when the requested sandbox image differs from the bootstrap
image: the host downloads registry layers into a valid OCI layout, attaches that
payload to a temporary bootstrap VM, and guest init runs `umoci raw unpack` onto
Linux-owned ext4 storage. The resulting disk is cached under
`<state-dir>/images/<cache-id>/rootfs.ext4` and attached read-only to later
sandboxes. Local Docker images are still exported as rootfs tar archives and
prepared inside the bootstrap VM. The driver checks that a prepared disk
contains the unpacked rootfs before caching it; on failure it caches nothing
and reports the image-prep console tail. Set `OPENSHELL_VM_IMAGE_PULL_CONCURRENCY` to
tune registry layer download parallelism (default `4`, maximum `16`).
Registry pulls in both caches use the resolved digest as an immutable reference.
The driver verifies the downloaded manifest against that digest before downloading
layers. For multi-platform images, it verifies the index and then the selected
platform manifest. Digest-pinned requests retain the caller's digest.
Cache keys hash source identities to keep cache and staging filenames bounded.
Bootstrap cache layout v6 and prepared-image layout v4 rebuild older entries on
first use; older cache files remain on disk but are not reused for registry images.
Both caches are scoped by source image identity and OpenShell version, so an
OpenShell upgrade builds a fresh guest rootfs instead of reusing one with an old
embedded supervisor. Host-side bootstrap layer assembly preserves relative
symlinks that remain inside the rootfs, but rejects absolute or escaping
cross-layer symlink traversal before applying later files or whiteouts. The
layer applier performs rootfs mutations relative to opened directory handles
and creates destination files without following symlinks.
The requested sandbox image is never selected as the bootstrap image. Operators
must configure either `bootstrap_image` or `default_image`; when both are empty,
the driver fails during startup.

Image and writable-overlay preparation run in owned worker processes. Stopping or deleting a sandbox cancels its worker and formatter processes, waits for them to exit, then removes the attempt's temporary files under `<state-dir>/images/preparations/`. New overlays, including retries after an interrupted first start, are built there and renamed into sandbox state only after completion. A file lock inherited by the worker's children keeps cleanup from deleting files that a process still owns. If cleanup cannot establish that the processes have stopped, the operation returns an error and retains both temporary files and sandbox state.

At startup, the driver reclaims inactive attempts in this directory. It preserves active attempts, committed image caches, and unmarked staging from older releases. Concurrent preparations serialize image-cache publication; an interrupted attempt cannot publish a partial disk over an existing cache entry. Gateway upload slots for `rootfs_tar_path` keep their existing, separate lifecycle.

Each sandbox gets its own sparse writable
`<state-dir>/sandboxes/<id>/overlay.ext4`. Guest init mounts overlayfs as `/`
with the prepared image rootfs as lowerdir when present, otherwise the bootstrap
rootfs is used directly. Writes to `/sandbox` and other mutable paths land in
the overlay while cached image disks remain unchanged. The overlay disk must be
large enough to hold the compressed payload, unpacked rootfs, and sandbox writes
during the first prepare.

The driver also writes the accepted `DriverSandbox` launch request to
`<state-dir>/sandboxes/<id>/sandbox.pb`. If the gateway restarts, it starts a
new VM driver process. During graceful shutdown, the gateway first sends the
shared `StopSandbox` request for each persisted running-intent sandbox, which
stops its launcher while retaining the launch request and `overlay.ext4`.
After driver initialization, the gateway sends the idempotent `StartSandbox`
request for that retained intent. Explicitly stopped sandboxes remain excluded.

Stop writes a marker in the sandbox state directory before terminating
the launcher and releasing host GPU and network allocations. It retains
`sandbox.pb`, `overlay.ext4`, and lifecycle-extension state. Startup registers
marked sandboxes without launching compute. Start removes the marker and uses
the normal persisted restore path with the existing overlay. Delete removes the
entire sandbox state directory, including a stop marker and overlay.

The host control writes and syncs a terminal tombstone when the canonical main
process exits, before it reports completion and while it retains the boundary
for exec and forwarding. Driver startup reports that sandbox as terminal
instead of relaunching the VM, even when the process exited successfully.

The driver does not embed a host supervisor. The standalone `openshell-driver-vm`
binary, in direct and `serve` mode, requires `OPENSHELL_VM_SUPERVISOR_BIN` to
name an existing file and refuses to start without it. `openshelld` runs its
own supervisor command and ignores the variable, unless it is built without
one, in which case it requires the variable like the standalone driver.

## Logs and debugging

Raise log verbosity for both processes:

```shell
RUST_LOG=openshell_server=debug,openshell_driver_vm=debug \
  target/debug/openshelld --config gateway.toml --compute-driver vm
```

The VM guest's serial console is appended to `<state-dir>/<sandbox-id>/console.log`. Sandbox IDs must match `[A-Za-z0-9._-]{1,128}` before the driver uses them in host paths. The gateway-owned compute-driver socket lives at `<state-dir>/run/<random>/driver.sock`; each launch gets its own directory under `run/`, created with owner-only permissions and removed with the driver's handle. On clean shutdown, the gateway finishes its work through the driver, releases it with the launch protocol's `Shutdown` call, and waits up to ten seconds for it to flush telemetry and exit. It then falls back to `SIGTERM`, waits five seconds, force-kills the driver if necessary, and removes the socket. A stop signal that reaches the driver from elsewhere, such as a service manager signalling every process of the gateway's unit, is deferred until the gateway releases the driver, the gateway exits, or 30 seconds pass. UDS clients must match the driver UID and provide the expected gateway process PID by default. Standalone same-UID UDS mode requires the explicit `--allow-same-uid-peer` development flag. TCP mode is disabled by default because it is unauthenticated; use `--allow-unauthenticated-tcp --bind-address 127.0.0.1:50061` only for local development.
The VM serial console is appended to `<state-dir>/sandboxes/<sandbox-id>/rootfs-console.log`. Host-supervisor stdout and stderr are written beside it as `supervisor.log` and `supervisor.err.log`. Sandbox IDs must match `[A-Za-z0-9._-]{1,128}` before the driver uses them in host paths. The gateway-owned compute-driver socket lives at `<state-dir>/run/<random>/driver.sock`; each launch gets its own directory under `run/`, created with owner-only permissions, and the gateway removes it on clean shutdown via `ManagedDriverProcess::drop`. UDS clients must match the driver UID and provide the expected gateway process PID by default. Standalone same-UID UDS mode requires the explicit `--allow-same-uid-peer` development flag. TCP mode is disabled by default because it is unauthenticated; use `--allow-unauthenticated-tcp --bind-address 127.0.0.1:50061` only for local development.

## Network isolation

VM sandboxes boot without a virtual NIC. The guest exposes only the protected
vsock channel used by `openshell-sandbox`; `openshell-supervisor` performs DNS,
policy evaluation, and external networking on the host. The driver does not
create TAP devices or install nftables/iptables rules.

## Prerequisites

- macOS on Apple Silicon, or Linux on aarch64/x86_64 with KVM
- Rust toolchain
- e2fsprogs (`mke2fs` or `mkfs.ext4`, plus `debugfs`) for root and overlay disk image creation and QEMU environment injection
- [Runtime artifacts, static Linux init and guest kernel](runtime/README.md)
- Docker or Podman socket on the local CLI/gateway host when building an image
  before `openshell sandbox create --from <image>`; the VM driver exports the
  image via the local container engine.
  Docker is tried first; if unavailable, the driver falls back to the Podman
  socket. On Linux, enable the Podman API socket with
  `systemctl --user start podman.socket`

## Binary builds

The Linux and macOS binary workflows in this repository build `openshelld`
with the Docker and Podman drivers only. Use the default Cargo features and
the [runtime artifacts](runtime/README.md) to build with VM support.

## Launched mode

```text
openshell-driver-vm serve --bind-socket <path> --expected-peer-pid <pid> --log-level <level>   < table.toml
openshell-driver-vm preflight                                                                  < table.toml
```

`settings_from_table` in `src/settings.rs` is the only place the table is parsed and validated. `serve` exits 78 on an invalid table. A setting the table leaves unset still falls back to the driver's environment variable (for example `OPENSHELL_VM_UPSTREAM_PROXY`), as it did when the gateway passed flags. The sandbox runtime path has no environment override. A `false` or an empty list in the table counts as unset for `enable_bind_mounts`, `provider_spiffe_allow_guest_tcp` and `nat64_prefixes`, so the environment can still enable them; an environment `false` for the two proxy acknowledgements means unset. The table rejects `guest_tls_ca`, `gateway_port` and the admission keys, which the gateway supplies in `Configure`. The driver binds its socket and answers `GetLaunchInfo` at once, but `ComputeDriver` calls return `UNAVAILABLE` and no VM state is created until `Configure` succeeds. `preflight` validates the table and exits.
