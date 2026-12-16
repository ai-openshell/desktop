#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# Stage the optional embedded guest kernel (kernel.zst) from the public
# sandbox-kernel OCI image. See crates/openshell-driver-vm/runtime/README.md.
#
# The image index is pinned by digest in pins.env (SANDBOX_KERNEL_INDEX_DIGEST).
# The script checks that the index matches the pin, resolves the platform
# manifest from it, downloads the single layer (oras verifies the layer digest),
# extracts the kernel file and compresses it to kernel.zst. The tag in
# SANDBOX_KERNEL_TAG is informational only.
#
# Usage:
#   ./download-guest-kernel.sh [--platform PLATFORM]
#
# Environment:
#   OPENSHELL_VM_RUNTIME_COMPRESSED_DIR - Output directory (default: target/vm-runtime-compressed)
#   SANDBOX_KERNEL_IMAGE, SANDBOX_KERNEL_INDEX_DIGEST - override the pins
#
# Platforms: linux-aarch64, linux-x86_64, darwin-aarch64
# Requires: oras (https://oras.land), jq, zstd, tar and shasum or sha256sum.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "${SCRIPT_DIR}/_lib.sh"
ROOT="$(vm_lib_root)"
source "${ROOT}/crates/openshell-driver-vm/runtime/pins.env"

OUTPUT_DIR="${OPENSHELL_VM_RUNTIME_COMPRESSED_DIR:-${ROOT}/target/vm-runtime-compressed}"

PLATFORM=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --platform)
            PLATFORM="$2"; shift 2 ;;
        --help|-h)
            sed -n '5,22p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2; exit 1 ;;
    esac
done

if [ -z "$PLATFORM" ]; then
    PLATFORM="$(detect_platform)"
fi

# The guest architecture decides the image platform and the file inside it.
case "$PLATFORM" in
    linux-x86_64)                 OCI_ARCH="amd64"; KERNEL_FILE="bzImage" ;;
    linux-aarch64|darwin-aarch64) OCI_ARCH="arm64"; KERNEL_FILE="Image" ;;
    *)
        echo "Error: Unsupported platform: ${PLATFORM}" >&2
        exit 1
        ;;
esac

for tool in oras jq zstd tar; do
    if ! command -v "$tool" &>/dev/null; then
        echo "Error: ${tool} is required." >&2
        [ "$tool" = oras ] && echo "  Install: https://oras.land/docs/installation" >&2
        exit 1
    fi
done

sha256_of() {
    if command -v sha256sum &>/dev/null; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

echo "==> Fetching guest kernel"
echo "    Image:    ${SANDBOX_KERNEL_IMAGE}"
echo "    Index:    ${SANDBOX_KERNEL_INDEX_DIGEST} (tag ${SANDBOX_KERNEL_TAG})"
echo "    Platform: linux/${OCI_ARCH} (${KERNEL_FILE})"
echo "    Output:   ${OUTPUT_DIR}/kernel.zst"
echo ""

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT
mkdir -p "$OUTPUT_DIR"

# Fetch a manifest by digest and fail unless the bytes hash to that digest.
# Usage: fetch_manifest <digest> <output>
fetch_manifest() {
    local digest="$1" output="$2" actual
    oras manifest fetch --output "$output" "${SANDBOX_KERNEL_IMAGE}@${digest}"
    actual="sha256:$(sha256_of "$output")"
    if [ "$actual" != "$digest" ]; then
        echo "Error: manifest digest mismatch for ${SANDBOX_KERNEL_IMAGE}" >&2
        echo "  expected: ${digest}" >&2
        echo "  actual:   ${actual}" >&2
        exit 1
    fi
}

fetch_manifest "$SANDBOX_KERNEL_INDEX_DIGEST" "${WORK_DIR}/index.json"

PLATFORM_DIGEST="$(jq -r --arg arch "$OCI_ARCH" '
    [.manifests[]? | select(.platform.os == "linux" and .platform.architecture == $arch)
     | .digest] | if length == 1 then .[0] else empty end' "${WORK_DIR}/index.json")"
if [ -z "$PLATFORM_DIGEST" ]; then
    echo "Error: the pinned index has no single linux/${OCI_ARCH} manifest." >&2
    exit 1
fi
fetch_manifest "$PLATFORM_DIGEST" "${WORK_DIR}/manifest.json"

LAYER_DIGEST="$(jq -r 'if (.layers | length) == 1 then .layers[0].digest else empty end' \
    "${WORK_DIR}/manifest.json")"
if [ -z "$LAYER_DIGEST" ]; then
    echo "Error: expected exactly one layer in ${PLATFORM_DIGEST}." >&2
    exit 1
fi

echo "    Manifest: ${PLATFORM_DIGEST}"
echo "    Layer:    ${LAYER_DIGEST}"
oras blob fetch --output "${WORK_DIR}/layer.tar.gz" "${SANDBOX_KERNEL_IMAGE}@${LAYER_DIGEST}"
if [ "sha256:$(sha256_of "${WORK_DIR}/layer.tar.gz")" != "$LAYER_DIGEST" ]; then
    echo "Error: layer digest mismatch for ${LAYER_DIGEST}" >&2
    exit 1
fi

# Extract only the one kernel file, never the rest of the layer.
tar -xzOf "${WORK_DIR}/layer.tar.gz" "./${KERNEL_FILE}" > "${WORK_DIR}/${KERNEL_FILE}" 2>/dev/null \
    || tar -xzOf "${WORK_DIR}/layer.tar.gz" "${KERNEL_FILE}" > "${WORK_DIR}/${KERNEL_FILE}"
if [ ! -s "${WORK_DIR}/${KERNEL_FILE}" ]; then
    echo "Error: /${KERNEL_FILE} is missing or empty in layer ${LAYER_DIGEST}." >&2
    exit 1
fi

echo ""
echo "==> Compressing with zstd (level 19)..."
compress_file "${WORK_DIR}/${KERNEL_FILE}" "${OUTPUT_DIR}/kernel.zst"

echo ""
echo "==> Staged ${OUTPUT_DIR}/kernel.zst"
echo "    Kernel sha256: $(sha256_of "${WORK_DIR}/${KERNEL_FILE}")"
echo "The driver build checks the kernel format and records this hash."
