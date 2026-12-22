# SPDX-License-Identifier: Apache-2.0

cd "$(git rev-parse --show-toplevel)"

# Cargo updates all crates from the same Git source together.
for lockfile in "${LOCKFILES[@]}"; do
  workspace=$(dirname "$lockfile")
  cargo update --manifest-path "$workspace/Cargo.toml" \
    -p openshell-core --precise "$OPENSHELL_REV"
done
