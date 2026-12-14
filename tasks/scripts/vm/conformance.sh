#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Starts openshelld with the VM driver linked in and runs conformance and the
# VM driver suite. Run it on a throwaway CI runner with KVM.
#
# Interim: the conformance suites of the other drivers run in a tmachine guest. This does on the
# host what tmachine's `binaries` installer does in the guest, until tmachine can describe the host
# it runs on.
#
# Inputs (environment):
#   OPENSHELLD_BIN                openshelld built with the VM driver, which is the gateway
#   BUNDLE                        OpenShell's pulled test-inputs bundle: the CLI and the prebuilt
#                                 openshell-conformance program come from it
#   OPENSHELL_DIR                 a checkout of ai-openshell/openshell at the commit of the inputs; its
#                                 e2e/support/conformance.sh runs the suite
#   RESULTS_DIR                   where the JUnit report goes
#   VM_SUITE_VARIANT              standard or corporate-proxy
#   VM_SUITE_ARCHIVE              nextest archive for tests/suites/drivers/vm

set -euo pipefail

: "${OPENSHELLD_BIN:?}" "${BUNDLE:?}" "${OPENSHELL_DIR:?}" "${RESULTS_DIR:?}"
: "${VM_SUITE_VARIANT:?}" "${VM_SUITE_ARCHIVE:?}"
# The layout of the bundle, in one place.
OPENSHELL_CLI_BIN="${BUNDLE}/tmachine-inputs/binaries/x86_64-unknown-linux-musl/openshell"
OPENSHELL_CONFORMANCE_BIN="${BUNDLE}/conformance/openshell-conformance-x86_64-unknown-linux-musl/openshell-conformance"
chmod +x "$OPENSHELLD_BIN" "$OPENSHELL_CLI_BIN" "$OPENSHELL_CONFORMANCE_BIN"
"$OPENSHELL_CONFORMANCE_BIN" list > /dev/null
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "${script_dir}/../../.." && pwd)"
suite_dir="${repo_root}/tests/suites/drivers/vm"
# shellcheck source=tasks/scripts/vm/suite-fixtures.sh
source "${script_dir}/suite-fixtures.sh"

GATEWAY_NAME=openshell
GATEWAY_PORT=17670
HOST_ALIAS=host.openshell.internal
# A pullable image for the tests that need a Python workload, as in OpenShell's e2e/support/conformance.sh.
PYTHON_IMAGE="ghcr.io/astral-sh/uv:0.12.17-python3.12-trixie-slim@sha256:9a59bb7206905ccaae4f7dab222fbac47c125a21e5fc16f43f427cd6c940ade3"

uid="$(id -u)"
gid="$(id -g)"
tls_dir="${HOME}/.local/state/openshell/tls"
config_dir="${HOME}/.config/openshell"
state_dir="$(mktemp -d /tmp/openshell-vm-XXXXXX)"
gateway_log="${state_dir}/openshelld.log"
gateway_pid=""
fixtures="$(mktemp -d /tmp/openshell-vm-fixtures-XXXXXX)"
work="$(mktemp -d)"
proxy_pid=""

cleanup() {
  local status=$?
  if [ "$status" -ne 0 ]; then
    echo "=== openshelld log ===" || true
    tail -n 300 "$gateway_log" 2>/dev/null || true
    find "$state_dir" -name 'rootfs-console.log' 2>/dev/null | while IFS= read -r console; do
      echo "=== VM console log: ${console} ==="
      cat "$console" || true
    done
    if [ -n "$proxy_pid" ]; then
      tail -n 100 "${fixtures}/proxy.stderr" "${OPENSHELL_TEST_CORPORATE_PROXY_LOG}" || true
    fi
  fi
  # Only the process this script started.
  if [ -n "$gateway_pid" ]; then
    kill "$gateway_pid" 2>/dev/null || true
  fi
  if [ -n "$proxy_pid" ]; then
    kill "$proxy_pid" 2>/dev/null || true
    wait "$proxy_pid" 2>/dev/null || true
  fi
  rm -rf -- "$fixtures" "$work"
}
trap cleanup EXIT

echo "==> Installing the CLI"
sudo install -m 0755 "$OPENSHELL_CLI_BIN" /usr/local/bin/openshell

echo "==> Configuring the gateway"
# openshelld includes the VM host alias in its generated server certificate.
# The VM host supervisor dials loopback but verifies that configured name.
mkdir -p "${config_dir}/gateway.d"
# Configure a gateway-managed VM driver and host bind mounts.
cat > "${config_dir}/gateway.d/90-vm.toml" <<TOML
[openshell]
version = 2

[openshell.gateway]
guest_tls_ca = "${tls_dir}/ca.crt"

[openshell.drivers.vm]
grpc_endpoint = "https://${HOST_ALIAS}:${GATEWAY_PORT}"
state_dir = "${state_dir}"
enable_bind_mounts = true
sandbox_uid = ${uid}
sandbox_gid = ${gid}
allow_driver_config = true
resource_admission = { enabled = false }
TOML

case "$VM_SUITE_VARIANT" in
  standard)
    test_binary=vm-driver
    export OPENSHELL_TEST_VM_STATE_DIR="$state_dir"
    export OPENSHELL_TEST_VM_SANDBOX_IDENTITY="${uid}:${gid}"
    configure_additional_ca "$fixtures" >> "${config_dir}/gateway.d/90-vm.toml"
    ;;
  corporate-proxy)
    test_binary=vm-corporate-proxy
    configure_corporate_proxy "$fixtures" >> "${config_dir}/gateway.d/90-vm.toml"
    ;;
  *)
    echo "Unknown VM_SUITE_VARIANT: ${VM_SUITE_VARIANT}" >&2
    exit 1
    ;;
esac

echo "==> Starting the gateway"
OPENSHELL_COMPUTE_DRIVER=vm OPENSHELL_SERVER_PORT="$GATEWAY_PORT" \
  OPENSHELL_LOCAL_TLS_DIR="$tls_dir" \
  nohup "$OPENSHELLD_BIN" >"$gateway_log" 2>&1 &
gateway_pid=$!
ready=""
for _ in $(seq 1 60); do
  kill -0 "$gateway_pid" 2>/dev/null || { echo "::error::openshelld exited during startup" >&2; exit 1; }
  if (exec 3<>"/dev/tcp/127.0.0.1/${GATEWAY_PORT}") 2>/dev/null; then ready=1; break; fi
  sleep 1
done
[ -n "$ready" ] || { echo "::error::openshelld did not listen on ${GATEWAY_PORT}" >&2; exit 1; }
openshell gateway add "https://127.0.0.1:${GATEWAY_PORT}" --local --name "$GATEWAY_NAME"

export OPENSHELL_GATEWAY="$GATEWAY_NAME"
export OPENSHELL_BIN=/usr/local/bin/openshell
export OPENSHELL_TEST_PYTHON_IMAGE="$PYTHON_IMAGE"
# Simultaneous VM launches crash a fresh gateway (ai-openshell/openshell#5902), as in OpenShell's
# own VM lane: run the tests one at a time.
export NEXTEST_TEST_THREADS=1
# Cold sandbox VMs take about 15 s after image preparation; allow for slower runners.
export OPENSHELL_PROVISION_TIMEOUT=180
mkdir -p "$RESULTS_DIR"
nextest_config="${OPENSHELL_DIR}/tests/runner/src/program-nextest.toml"
status=0
if [ "$VM_SUITE_VARIANT" = standard ]; then
  # Run conformance with desktop's known failures and OpenShell's host runner.
  OPENSHELL_TEST_UNSUPPORTED="$(OPENSHELL_UNSUPPORTED_FILE="${repo_root}/tests/unsupported.yaml" \
    "${OPENSHELL_DIR}/tasks/scripts/suite-unsupported.sh" vm)"
  export OPENSHELL_TEST_UNSUPPORTED OPENSHELL_CONFORMANCE_BIN
  export OPENSHELL_CONFORMANCE_JUNIT="${RESULTS_DIR}/conformance-vm.xml"
  # shellcheck source=/dev/null
  source "${OPENSHELL_DIR}/e2e/support/conformance.sh"
  e2e_run_openshell_conformance VM || status=$?
  unset OPENSHELL_TEST_UNSUPPORTED
else
  "$OPENSHELL_CONFORMANCE_BIN" ready
fi

echo "==> Running the VM driver suite (${VM_SUITE_VARIANT})"
mkdir -p "${work}/suite"
suite_status=0
cargo-nextest nextest run \
  --archive-file "$VM_SUITE_ARCHIVE" --workspace-remap "$suite_dir" \
  --extract-to "${work}/suite" --config-file "$nextest_config" \
  --profile openshell --no-tests fail -E "binary(=${test_binary})" || suite_status=$?
# Nextest writes reports under the remapped workspace, even when it extracts
# binaries elsewhere.
report="${suite_dir}/target/nextest/openshell/junit.xml"
if [ -f "$report" ]; then
  mv "$report" "${RESULTS_DIR}/vm-${VM_SUITE_VARIANT}.xml"
elif [ "$suite_status" -eq 0 ]; then
  echo "::error::VM suite passed but nextest did not write ${report}"
  suite_status=1
fi
exit "$((status == 0 ? suite_status : status))"
