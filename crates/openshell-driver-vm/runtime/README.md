# VM Driver Runtime

> Status: Experimental. VM support is under active development and may change.

## Build inputs

The VM driver links libkrun through Cargo. For a runnable build, set
`OPENSHELL_VM_RUNTIME_COMPRESSED_DIR` to a directory containing these
individually zstd-compressed executables before running Cargo.

| File | Target |
|---|---|
| `openshell-sandbox.zst` | Linux guest |
| `openshell-supervisor.zst` | Native host |
| `openshell-vm-init.zst` | Linux guest |
| `umoci.zst` | Linux guest |

Without this directory, a clean build uses empty resources for development
and tests.

The guest kernel mounts the read-only ext4 disk at `/dev/vda` and runs
`/srv/openshell-vm-sandbox-init.sh` as PID 1. The script mounts the writable
overlay and calls `openshell-vm-init prepare-network` to bring up loopback.
This boot path needs no separate libkrun init binary.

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
