# VM Driver Runtime

> Status: Experimental. VM support is under active development and may change.

## Build inputs

The VM driver links libkrun through Cargo. For a runnable build, set
`OPENSHELL_VM_RUNTIME_COMPRESSED_DIR` to a directory containing these
individually zstd-compressed executables before running Cargo.

| File | Target |
|---|---|
| `umoci.zst` | Linux guest |

Without this directory, a clean build uses empty resources for development
and tests.

The guest sandbox is not embedded. Configure `sandbox_runtime_path` with the host
path to a static Linux `openshell-sandbox` built for the guest architecture from
the same OpenShell release or commit as the gateway and supervisor.

## Guest kernel source

`kernel_path` names a host kernel file. Alternatively `kernel_image` names an
OCI image the driver fetches the kernel from when it starts, for example
`quay.io/ai-openshell/sandbox-kernel@sha256:a82e2cdb6a3b3a2b75a4404a0020099405d989250456019bad494c7f619eeec8`
(tag `linux-lts-6.18.67`). It is an image index with linux/amd64 and linux/arm64
manifests. Each has one gzip layer holding `bzImage` (amd64) or `Image` (arm64)
next to `vmlinux` and `vmlinux.config`; the driver selects the kernel by its
member name (`bzImage` or `Image`) and never uses `vmlinux`. It
verifies the layer digest, caps the compressed and decompressed size at 128 MiB,
checks the kernel header and caches the file by layer digest under its state
directory next to a file recording its SHA-256. A cached kernel that is not a
regular file within the size limit, no longer matches that hash or fails the
header check is downloaded again. Registry credentials work as for the sandbox
binary (`OPENSHELL_REGISTRY_TOKEN` for a registry listed in
`OPENSHELL_REGISTRY_HOSTS`). The cached file
then serves as `kernel_path`, so it is pinned and
verified like any other kernel. A `kernel_path` takes precedence over the image.

The guest kernel mounts the read-only ext4 disk at `/dev/vda` and runs
`/opt/openshell/bin/openshell-sandbox vm-init` as PID 1.
The sandbox binary handles guest initialization and brings up loopback.

## Guest kernel

Set `kernel_path` in [`[openshell.drivers.vm]`](../README.md#building-and-starting-the-vm-driver)
or pass `--kernel-path` when running the standalone driver directly. Both
image preparation and sandbox launch use this local file for libkrun.
Use a Linux kernel with
the [sandbox kernel options](https://github.com/ai-openshell/sandbox-kernels)
for the guest architecture.

| Architecture | File | Required format |
|---|---|---|
| x86_64 | `bzImage` | gzip-compressed ELF payload (`CONFIG_KERNEL_GZIP=y`) |
| aarch64 | `Image` | Uncompressed arm64 kernel |

The VM driver opens the kernel at startup and records its SHA-256 digest.
Before each libkrun boot, including image preparation and sandbox restarts,
it checks the contents of the open file. An in-place change blocks the boot.

To upgrade, write the new kernel alongside the old one and atomically rename
it over `kernel_path`. The running driver keeps using the original file.
Restart the gateway or standalone driver to adopt the new kernel. This also
applies to existing sandboxes the next time they boot.

### Debian and macOS packaging

The current Debian and macOS release binaries omit the VM driver. For a
VM-enabled build, the Debian packaging or Homebrew formula should fetch the
[upstream kernel artifact](https://github.com/ai-openshell/sandbox-kernels)
for the guest architecture and install the file listed above. For example,
`quay.io/ai-openshell/sandbox-kernel:linux-lts-6.18.67` contains `/bzImage`
on `linux/amd64` and `/Image` on `linux/arm64` (including Apple silicon guests).
Set `kernel_path` to the installed file. The driver never pulls the artifact.

### QEMU

QEMU uses the kernel selected by the launch plan or, by default,
`$OPENSHELL_VM_RUNTIME_DIR/vmlinux`.

## Legacy runtime archives

The scripts under `tasks/scripts/vm/` and the on-demand
`release-vm-kernel.yml` workflow still package libkrun and libkrunfw with
umoci. Their `pins.env` and `kernel/openshell.kconfig` apply to those archives.
The direct boot path uses neither shared library. The archives provide umoci
but omit the standalone kernel image.

`package-vm-runtime.sh` records the archive's build inputs in `provenance.json`.
For archives from the `ai-openshell/openshell` repository, verify the release
attestation with the matching repository name.

```shell
gh attestation verify vm-runtime-linux-x86_64.tar.zst -R ai-openshell/openshell
```

For archives produced before the repository moved, use the original owner.

```shell
gh attestation verify vm-runtime-linux-x86_64.tar.zst --owner NVIDIA --signer-repo NVIDIA/OpenShell
```
