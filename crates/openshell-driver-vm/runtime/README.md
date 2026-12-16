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

`kernel.zst` is an optional fifth input: the [guest kernel](#guest-kernel) for
the build's architecture. When it is missing or empty the driver embeds no
kernel and needs `kernel_path` at runtime.

Without this directory, a clean build uses empty resources for development
and tests.

The guest kernel mounts the read-only ext4 disk at `/dev/vda` and runs
`/srv/openshell-vm-sandbox-init.sh` as PID 1. The script mounts the writable
overlay and calls `openshell-vm-init prepare-network` to bring up loopback.
This boot path needs no separate libkrun init binary.

## Guest kernel

libkrun boots a Linux kernel for the guest architecture, either one embedded
in the driver or one named by configuration. `kernel_path` always wins, and
the driver does not fall back to the embedded kernel when `kernel_path` is set
but invalid. The VM driver is unavailable only when there is neither.

- **`kernel_path`** in [`[openshell.drivers.vm]`](../README.md#building-and-starting-the-vm-driver),
  or `--kernel-path` when running the standalone driver directly, names a local
  file. Both image preparation and sandbox launch use it.
- **Embedded kernel**: put `kernel.zst` (the zstd-compressed kernel file) in
  `OPENSHELL_VM_RUNTIME_COMPRESSED_DIR`. `build.rs` decompresses it, runs the
  same header check as the runtime and fails the build for a wrong-architecture
  or wrongly compressed kernel. It then embeds the file and the SHA-256 of the
  decompressed kernel. libkrun needs a file path, so the driver extracts the
  kernel once into `$XDG_CACHE_HOME/openshell/vm-kernel` (`~/.cache/...`, or
  `~/Library/Caches/...` on macOS). The directory is mode 0700, the file is
  written to a temporary name and renamed, symlinks are not followed, and the
  file name carries the content hash. The format is checked again before each
  use.

`openshell_driver_vm::embedded_kernel_digest()` returns that SHA-256 (or
`None` without an embedded kernel), so the kernel a sandbox booted with can be
recorded as its identity.

To stage `kernel.zst` from the public
[sandbox kernel](https://github.com/ai-openshell/sandbox-kernels) image, run
`tasks/scripts/vm/download-guest-kernel.sh`. It needs `oras`, `jq` and `zstd`
on the `PATH`; the repository's `mise.toml` pins `oras` (`mise install`), but
the script does not call mise. The script pins the image index by digest
(`SANDBOX_KERNEL_INDEX_DIGEST` in `pins.env`; the tag `linux-lts-6.18.67` is
informational), picks the `linux/amd64` or `linux/arm64` manifest from that
index, downloads its single layer and extracts one file, `/bzImage` or
`/Image`. It fails if a manifest or the layer does not match its digest. To
move the pin, update the digest in `pins.env` and rerun the script.

Any Linux kernel with the
[sandbox kernel options](https://github.com/ai-openshell/sandbox-kernels)
for the guest architecture works.

| Architecture | File | Required format |
|---|---|---|
| x86_64 | `bzImage` | gzip-compressed ELF payload (`CONFIG_KERNEL_GZIP=y`) |
| aarch64 | `Image` | Uncompressed arm64 kernel |

### Debian and macOS packaging

The current Debian and macOS release binaries omit the VM driver. For a
VM-enabled build, the Debian packaging or Homebrew formula should either embed
the kernel by staging `kernel.zst` with `download-guest-kernel.sh`, or install
the file listed above and set `kernel_path`. The image
`quay.io/ai-openshell/sandbox-kernel` contains `/bzImage` on `linux/amd64` and
`/Image` on `linux/arm64` (including Apple silicon guests). The driver never
pulls the artifact at runtime.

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
