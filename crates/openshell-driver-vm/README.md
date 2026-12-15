# openshell-driver-vm

> Status: Experimental. The VM compute driver is under active development.

The VM driver runs inside `openshelld` and uses libkrun. `openshell-supervisor` runs as a native host process, while `openshell-sandbox` runs as capability-free PID 1 inside each microVM and applies guest-local isolation over virtio-vsock.

New VM generations initiate the control connection to host CID 2 over vsock.
Libkrun forwards that guest connection to the supervisor's protected Unix
socket; QEMU uses a host vsock listener on a per-guest port and checks the guest
CID before TLS authentication. Existing protocol roles and authorization stay
unchanged. Running legacy generations retain their original descriptors.
For new VMs, use an `openshell-sandbox` binary built for the guest architecture
from the same OpenShell release or commit as the gateway and host supervisor.
The driver checks the ELF header only and cannot detect a version mismatch.

The driver embeds libkrun, libkrunfw, the guest OCI unpacker, and the custom kernel runtime. It does not embed the guest sandbox: `sandbox_bin_path` names the static Linux `openshell-sandbox` binary on the host, and the driver installs that file in every bootstrap root disk. Each sandbox boots from a cached immutable bootstrap ext4 root disk plus a per-sandbox writable overlay disk. When the requested sandbox image differs from the bootstrap image, the driver prepares a read-only image ext4 disk inside a bootstrap VM and mounts that unpacked rootfs as the sandbox lowerdir.

Guest init sets up missing `/dev/fd` and standard-stream links after attempting to mount procfs and devtmpfs. It preserves links to the matching `/proc/self/fd` paths and standard-stream links through absolute or relative `dev/fd` references such as `/dev/fd/0` and `fd/0`. These links refer to the process that opens them. Conflicting entries stop boot. If a missing link cannot be created, such as when `/dev` is read-only, guest init logs a warning and continues. Bash process substitution still needs a working `/dev/fd` when it reads the init manifest.

## How it fits together

Caller driver config is disabled by default, including upload workflows
encoded in driver JSON. GPU devices and their trusted VFIO plumbing are
temporarily exempt from approval labels; existing GPU selection validation
still applies. Private rootfs staging does not authorize arbitrary host paths.
The gateway resolves the admission policy before constructing the VM driver.
See [resource admission configuration](../../docs/how-it-works/gateways/configuration.mdx#external-resource-admission).

```mermaid
flowchart LR
    subgraph host["Host"]
        gateway["openshelld"]
        driver["VM driver<br/>libkrun"]
        supervisor["openshell-supervisor<br/>host policy supervisor"]
        gateway <-->|"in process"| driver
        supervisor <-->|"authenticated gRPC<br/>policy + relay"| gateway
    end

    subgraph guest["Per-sandbox microVM"]
        init["/srv/openshell-vm-<br/>sandbox-init.sh"]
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

## Local build and startup

```shell
# 1. Stage runtime artifacts into target/vm-runtime-compressed/
mise run vm:setup
mise run vm:supervisor          # builds guest init and the native host supervisor

# 2. Build openshelld with the VM driver and host supervisor
OPENSHELL_VM_RUNTIME_COMPRESSED_DIR=$PWD/target/vm-runtime-compressed \
  cargo build -p openshell-desktop --bin openshelld

# 3. macOS only: codesign openshelld for Hypervisor.framework
codesign \
  --entitlements crates/openshell-driver-vm/entitlements.plist \
  --force -s - target/debug/openshelld

# 4. Start the gateway with the VM driver
mkdir -p /tmp/openshell-vm-driver-$USER-vm-dev .cache/gateway-vm
cat > .cache/gateway-vm/gateway.toml <<EOF
[openshell]
version = 2

[openshell.gateway]
compute_driver = "vm"
disable_tls = true

[openshell.drivers.vm]
default_image = "<compatible-image>"
grpc_endpoint = "http://127.0.0.1:18081"
sandbox_bin_path = "/path/to/openshell-sandbox"
state_dir = "/tmp/openshell-vm-driver-$USER-vm-dev"
EOF

target/debug/openshelld \
  --config .cache/gateway-vm/gateway.toml \
  --db-url "sqlite:.cache/gateway-vm/gateway.db?mode=rwc" \
  --port 18081
```

## Gateway and driver configuration

Select the VM driver with `compute_driver = "vm"` in `[openshell.gateway]`.
Configure its settings in `[openshell.drivers.vm]`.

| Configuration key | Default | Purpose |
|---|---|---|
| `grpc_endpoint` | Gateway loopback URL | URL the host supervisor uses to reach the gateway. |
| `state_dir` | OpenShell state directory under `vm-driver` | Per-sandbox overlay disks, console logs and image cache. |
| `runtime_dir` | Embedded runtime | Host directory containing the VM runtime. |
| `supervisor_bin_path` | Bundled supervisor | Host executable to run as the VM supervisor. |
| `gpu` | `false` | Enable GPU passthrough on supported hosts. |
| `gpu_vcpus` | `4` | Default vCPUs for GPU workloads. |
| `gpu_mem_mib` | `8192` | Default memory for GPU workloads, in MiB. |
| `image_pull_concurrency` | `4` | Parallel layer downloads per pull. Must be positive and is capped at 16. |
| `registry_token_file` | unset | Host file containing the registry token. Omit for anonymous pulls. The same credentials apply to all VM registry pulls. |
| `registry_username` | unset | Username for token authentication. Required outside GHCR, where it defaults to `__token__`. |
| `default_image` | OpenShell base image | Sandbox image used when a create request omits one. |
| `bootstrap_image` | unset | VM runtime image used as the immutable bootstrap root disk. Falls back only to the operator-configured `default_image`; the driver refuses to start when both are empty. |
| `sandbox_bin_path` | unset | Required. Host path to the static Linux `openshell-sandbox` binary that runs as guest PID 1. The driver refuses to start when it is unset, unreadable, or not a Linux ELF file, and gateway auto-detection then reports the driver as unavailable. The file is read each time a bootstrap root disk is prepared and its contents are part of the root disk cache key, so a replaced binary takes effect for the next sandbox. It is never looked up on `$PATH`. |
| `vcpus` | `2` | vCPUs per sandbox. |
| `mem_mib` | `2048` | Memory per sandbox, in MiB. |
| `overlay_disk_mib` | `4096` | Sparse writable overlay disk size per sandbox, in MiB. |
| `krun_log_level` | `1` | libkrun verbosity (0-5). |
| `https_proxy` | unset | Corporate forward proxy (`http://host:port` or `https://host:port`) that host control chains policy-approved TLS CONNECT egress through. Host-loopback proxy URLs work because control runs on the gateway host. |
| `no_proxy` | unset | Comma-separated bypass list for the corporate proxy only. OpenShell policy evaluation still applies. |
| `proxy_auth_file` | unset | Gateway-host path to a validated `user:pass` credential file. Staged root-only into the per-sandbox overlay and removed with the sandbox; credentials never enter logs or process arguments. |
| `proxy_auth_allow_insecure` | unset | Required with `proxy_auth_file` against an `http://` proxy: acknowledges that Basic auth is cleartext on the connection to the proxy. |
| `proxy_connect_by_hostname` | unset | Send hostnames rather than validated IPs in CONNECT. Last resort for proxies whose ACLs reject IP CONNECT targets. |
| `proxy_ca_bundle` | unset | Gateway-host PEM CA bundle trusted for the corporate proxy and TLS-intercepted server certificates. The driver validates it and stages it at a fixed non-secret guest path in the protected overlay. Requires `https_proxy`. |
| `provider_spiffe_workload_api_tcp_endpoint` | unset | Explicit guest-reachable `tcp:IP:port` SPIFFE Workload API listener for provider token exchange. It requires `provider_spiffe_allow_guest_tcp = true`; a host UNIX socket is never silently exposed to a VM guest. |
| `enable_bind_mounts` | `false` | Allow per-sandbox `driver_config.vm.mounts` host directory shares (libkrun virtiofs only). The driver writes a `tag\ttarget\tmode` manifest to `/.openshell/mounts.manifest` in the overlay, and guest init mounts each share after `/sandbox` ownership fixups. Rejected while resource admission is enabled. |

The proxy settings are operator-owned and deployment-level: they are not accepted through `template.driver_config.vm`, and the driver passes them only to native host control. Every present-but-invalid value is fatal at gateway or sandbox startup rather than degrading to a direct dial.

Validate the file with `openshelld config preflight --config .cache/gateway-vm/gateway.toml`.

## Verifying the gateway

With the CLI connected to the gateway, run

```shell
openshell status
openshell sandbox create --name demo --from <compatible-image>
openshell sandbox connect demo
```

First sandbox takes 10–30 seconds to boot (image fetch/prepare/cache + libkrun + guest init). If `--from` is omitted, the VM driver uses the gateway's configured default sandbox image. Subsequent creates reuse the prepared image cache and create only a sparse per-sandbox `overlay.ext4` before boot.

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
and reports the image-prep console tail. Set `image_pull_concurrency` to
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

`openshelld` runs its bundled host supervisor through the `supervisor` subcommand.
Set `supervisor_bin_path` to run a separate host executable. Builds without the
supervisor feature extract the embedded host supervisor into `<state-dir>/host-runtime`
when no path is configured.

## Logs and debugging

The VM serial console is appended to `<state-dir>/sandboxes/<sandbox-id>/rootfs-console.log`.
Host supervisor output is written beside it as `supervisor.log` and `supervisor.err.log`.

## Network isolation

VM sandboxes boot without a virtual NIC. The guest exposes only the protected
vsock channel used by `openshell-sandbox`; `openshell-supervisor` performs DNS,
policy evaluation, and external networking on the host. The driver does not
create TAP devices or install nftables/iptables rules.

## Prerequisites

- macOS on Apple Silicon, or Linux on aarch64/x86_64 with KVM
- Rust toolchain
- e2fsprogs (`mke2fs` or `mkfs.ext4`, plus `debugfs`) for root and overlay disk image creation and QEMU environment injection
- Guest-init cross-compile toolchain (needed on macOS, and on Linux when host arch differs from the guest):
  - Matching static guest target: `rustup target add aarch64-unknown-linux-musl` (or `x86_64-unknown-linux-musl` for an amd64 guest)
  - `cargo install --locked cargo-zigbuild` and `brew install zig` (or distro equivalent) to cross-compile `openshell-vm-init`.
- [mise](https://mise.jdx.dev/) task runner
- Docker or Podman socket on the local CLI/gateway host when building an image
  before `openshell sandbox create --from <image>`; the VM driver exports the
  image via the local container engine.
  Docker is tried first; if unavailable, the driver falls back to the Podman
  socket. On Linux, enable the Podman API socket with
  `systemctl --user start podman.socket`
- `gh` CLI (used by `mise run vm:setup` to download pre-built runtime artifacts)
