#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Run the OpenShell conformance suite against the Docker driver built here, run as
# an external driver in a tmachine VM.
#
#   OPENSHELL_SRC=<url-or-path> OPENSHELL_REV=<rev> INPUTS=<dir> scripts/conformance-docker.sh
#
# OPENSHELL_SRC  NVIDIA/OpenShell clone or URL holding OPENSHELL_REV (default: the upstream repo).
# OPENSHELL_REV  OpenShell commit to test against (needs the deb-external-docker-driver installer, i.e. main).
# INPUTS         Directory laid out like OpenShell's `artifacts/`:
#                  packages/openshell.deb, images/openshell-{supervisor,sandbox}-tmachine.tar, openshell-conformance
# DRIVER_BINARY  Optional prebuilt openshell-driver-docker for the guest; otherwise built in the
#                OpenShell nix devshell (BUILD_IN_CONTAINER=1: in a rust container instead).
#
# The guest has the host's architecture (tmachine boots only host-arch guests).
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
: "${OPENSHELL_SRC:=https://github.com/NVIDIA/OpenShell}"
: "${OPENSHELL_REV:?set OPENSHELL_REV}"
: "${INPUTS:?set INPUTS to a directory laid out like the OpenShell artifacts directory}"
WORK=${WORK:-$here/target/conformance-docker}

case "$(uname -m)" in
  arm64|aarch64) triple=aarch64-unknown-linux-gnu ;;
  x86_64) triple=x86_64-unknown-linux-gnu ;;
  *) echo "unsupported host architecture $(uname -m)" >&2; exit 1 ;;
esac

# 1. A scratch OpenShell checkout. Never an existing one. OpenShell's own
#    `deb-external-docker-driver` installer runs the driver as a service.
os=$WORK/openshell
rm -rf "$os"
git clone -q --no-local "$OPENSHELL_SRC" "$os"
git -C "$os" fetch -q "$OPENSHELL_SRC" '+refs/remotes/*:refs/src/remotes/*' 2>/dev/null || true
git -C "$os" checkout -q --detach "$OPENSHELL_REV"

# 2. The driver, for the guest, built in OpenShell's nix devshell (the toolchain and
#    cross compilers CI uses). DRIVER_BINARY skips this; BUILD_IN_CONTAINER=1 uses a
#    rust container instead, if the devshell cannot cross-build on this host.
driver=${DRIVER_BINARY:-}
if [ -z "$driver" ]; then
  out=$WORK/driver-build
  mkdir -p "$out"
  if [ "${BUILD_IN_CONTAINER:-0}" = 1 ]; then
    docker run --rm -v "$here":/src:ro -v "$out":/out -e CARGO_TARGET_DIR=/out/target \
      -w /src rust:1.95-bookworm cargo build --release --locked -p openshell-driver-docker
    driver=$out/target/release/openshell-driver-docker
  else
    # RUSTC_WRAPPER is cleared and mise trusted for the scratch checkout (see OpenShell docs).
    (cd "$os" && MISE_TRUSTED_CONFIG_PATHS="$os" RUSTC_WRAPPER= nix develop -c \
      cargo build --release --locked --target "$triple" \
        --manifest-path "$here/Cargo.toml" -p openshell-driver-docker --target-dir "$out/target")
    driver=$out/target/$triple/release/openshell-driver-docker
  fi
fi

# 3. Inputs: the driver plus the OpenShell artifacts.
mkdir -p "$os/artifacts/external-drivers/$triple"
cp "$driver" "$os/artifacts/external-drivers/$triple/openshell-driver-docker"
cp -R "$INPUTS/." "$os/artifacts/"
for f in packages/openshell.deb images/openshell-supervisor-tmachine.tar images/openshell-sandbox-tmachine.tar openshell-conformance; do
  [ -e "$os/artifacts/$f" ] || { echo "missing input artifacts/$f" >&2; exit 1; }
done

# 4. Run the conformance program in a Docker environment with the packaged gateway and the
#    external driver installed as a service.
cd "$os"
exec nix run .#openshell-test-runner -- run \
  --environment ubuntu-docker-rootful \
  --installer deb-external-docker-driver \
  --family conformance \
  --gateway openshell \
  --program artifacts/openshell-conformance \
  "$@"
