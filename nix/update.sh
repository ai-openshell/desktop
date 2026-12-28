# SPDX-License-Identifier: Apache-2.0

cd "$(git rev-parse --show-toplevel)"

nix flake update sandbox-kernels

if [[ -n "${GHCR_TOKEN:-}" ]]; then
  echo "$GHCR_TOKEN" | oras resolve --username "$GITHUB_ACTOR" --password-stdin \
    "ghcr.io/ai-openshell/openshell/test-inputs:$OPENSHELL_REV"
fi

# Cargo updates all crates from the same Git source together.
for lockfile in "${LOCKFILES[@]}"; do
  workspace=$(dirname "$lockfile")
  cargo update --manifest-path "$workspace/Cargo.toml" \
    -p openshell-core --precise "$OPENSHELL_REV"
done

nix flake check --no-update-lock-file --print-build-logs
