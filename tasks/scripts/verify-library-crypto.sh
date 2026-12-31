#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0

# Verify the drivers keep their AWS-LC crypto backend in every build mode.
# Ported from ai-openshell/openshell PR #5046, which asserts the same for the
# products that remain in that repository.

set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

for product in openshell-driver-docker openshell-driver-podman openshell-driver-vm; do
  for mode in default minimal; do
    # The minimal VM package builds guest init only, which performs no crypto.
    # Asserting that it stays crypto-free only becomes possible once the
    # workspace pins an openshell commit where openshell-core's crypto
    # dependency is optional (ai-openshell/openshell#5046); at the current pin
    # openshell-core still pulls openshell-crypto unconditionally.
    if [[ "$product:$mode" == openshell-driver-vm:minimal ]]; then
      continue
    fi
    args=(--locked -p "$product")
    if [[ "$mode" == minimal ]]; then args+=(--no-default-features); fi
    tree=$(cargo tree "${args[@]}" --edges normal,build --target all --prefix none --format '{p} {f}')
    if ! grep -E '^openshell-crypto v.*[ ,]aws-lc(,|$)' <<< "$tree" >/dev/null; then
      echo "ERROR: $product ($mode) lost its AWS-LC backend" >&2
      exit 1
    fi
  done
done
