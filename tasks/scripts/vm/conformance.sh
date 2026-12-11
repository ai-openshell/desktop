#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Runs openshelld (built here, with the VM driver linked in) as the gateway on this machine and runs
# OpenShell's prebuilt conformance program against it, with OpenShell's CLI from its test-inputs
# bundle. The machine is changed (a state directory, the CLI in /usr/local/bin): run it on a
# throwaway CI runner with KVM, never on a workstation.
#
# Interim: the conformance suites of the other drivers run in a tmachine guest. This does on the
# host what tmachine's `binaries` installer does in the guest, until tmachine can describe the host
# it runs on.
#
# Inputs (environment):
#   OPENSHELLD_BIN                openshelld built with the VM driver, which is the gateway
#   OPENSHELL_CLI_BIN             OpenShell's openshell CLI
#   OPENSHELL_CONFORMANCE_BIN     OpenShell's prebuilt openshell-conformance program
#   OPENSHELL_DIR                 a checkout of ai-openshell/openshell at the commit of the inputs; its
#                                 e2e/support/conformance.sh runs the suite
#   RESULTS_DIR                   where the JUnit report goes

set -euo pipefail

: "${OPENSHELLD_BIN:?}" "${OPENSHELL_CLI_BIN:?}"
: "${OPENSHELL_CONFORMANCE_BIN:?}" "${OPENSHELL_DIR:?}" "${RESULTS_DIR:?}"
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"

GATEWAY_NAME=openshell
GATEWAY_PORT=17670
# A pullable image for the tests that need a Python workload, as in OpenShell's e2e/support/conformance.sh.
PYTHON_IMAGE="ghcr.io/astral-sh/uv:0.12.17-python3.12-trixie-slim@sha256:9a59bb7206905ccaae4f7dab222fbac47c125a21e5fc16f43f427cd6c940ade3"

uid="$(id -u)"
gid="$(id -g)"
tls_dir="${HOME}/.local/state/openshell/tls"
config_dir="${HOME}/.config/openshell"
state_dir="$(mktemp -d /tmp/openshell-vm-XXXXXX)"
gateway_log="${state_dir}/openshelld.log"
gateway_pid=""

cleanup() {
  local status=$?
  if [ "$status" -ne 0 ]; then
    echo "=== openshelld log ===" || true
    tail -n 300 "$gateway_log" 2>/dev/null || true
    find "$state_dir" -name 'rootfs-console.log' 2>/dev/null | while IFS= read -r console; do
      echo "=== VM console log: ${console} ==="
      cat "$console" || true
    done
  fi
  # Only the process this script started.
  if [ -n "$gateway_pid" ]; then
    kill "$gateway_pid" 2>/dev/null || true
  fi
}
trap cleanup EXIT

echo "==> Installing the CLI"
sudo install -m 0755 "$OPENSHELL_CLI_BIN" /usr/local/bin/openshell

echo "==> Configuring the gateway"
# openshelld generates its own mTLS and JWT material under tls_dir on a fresh machine and installs
# the client bundle the CLI discovers; the sandboxes need the CA it generates.
#
# Workaround: the sandboxes must reach the gateway by a name in its server certificate. The names
# the VM driver accepts for the host are host.openshell.internal, host.containers.internal and
# host.docker.internal, but openshelld's generated certificate covers only the last two (and
# localhost and the loopback addresses), so with host.openshell.internal the supervisor rejects the
# certificate (BadCertificate) and every sandbox fails to start. Use a name that is in the
# certificate until openshelld adds host.openshell.internal when the VM driver is enabled.
mkdir -p "${config_dir}/gateway.d"
# The settings of OpenShell's own VM lane for a gateway-managed driver (e2e/rust/e2e-vm.sh).
cat > "${config_dir}/gateway.d/90-vm.toml" <<TOML
[openshell]
version = 2

[openshell.gateway]
guest_tls_ca = "${tls_dir}/ca.crt"

[openshell.drivers.vm]
grpc_endpoint = "https://host.containers.internal:${GATEWAY_PORT}"
state_dir = "${state_dir}"
enable_bind_mounts = true
sandbox_uid = ${uid}
sandbox_gid = ${gid}
allow_driver_config = true
resource_admission = { enabled = false }
TOML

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

echo "==> Running OpenShell's conformance suite against the VM driver"
export OPENSHELL_GATEWAY="$GATEWAY_NAME"
export OPENSHELL_BIN=/usr/local/bin/openshell
export OPENSHELL_TEST_PYTHON_IMAGE="$PYTHON_IMAGE"
# Simultaneous VM launches crash a fresh gateway (ai-openshell/openshell#5902), as in OpenShell's
# own VM lane: run the tests one at a time.
export NEXTEST_TEST_THREADS=1
# Cold sandbox VMs take about 15 s after image preparation; allow for slower runners.
export OPENSHELL_PROVISION_TIMEOUT=180
# The known failures are this repository's (tests/unsupported.yaml), not OpenShell's.
OPENSHELL_TEST_UNSUPPORTED="$(OPENSHELL_UNSUPPORTED_FILE="${repo_root}/tests/unsupported.yaml" \
  "${OPENSHELL_DIR}/tasks/scripts/suite-unsupported.sh" vm)"
export OPENSHELL_TEST_UNSUPPORTED

# OpenShell's own helper owns the suite invocation: the nextest profile and the JUnit handling.
# It reads OPENSHELL_BIN, OPENSHELL_CONFORMANCE_BIN, OPENSHELL_TEST_UNSUPPORTED and the report path.
export OPENSHELL_CONFORMANCE_BIN
export OPENSHELL_CONFORMANCE_JUNIT="${RESULTS_DIR}/conformance-vm.xml"
# shellcheck source=/dev/null
. "${OPENSHELL_DIR}/e2e/support/conformance.sh"
e2e_run_openshell_conformance VM
