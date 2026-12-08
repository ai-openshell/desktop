#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Installs OpenShell's packaged gateway on this machine, configures it to launch the VM driver under
# test, and runs OpenShell's prebuilt conformance program against the installed gateway. The machine is changed (packages, a systemd user manager, services): run it on a
# throwaway CI runner with KVM, never on a workstation.
#
# Interim: the conformance suites of the other drivers run in a tmachine guest. This does what
# tmachine's `deb` installer does for the Docker driver, on the host,
# until tmachine can describe the host it runs on.
#
# Inputs (environment):
#   OPENSHELL_DEB                 OpenShell's gateway deb
#   OPENSHELL_VM_DRIVER_BIN       the VM driver under test
#   OPENSHELL_VM_SUPERVISOR_BIN   the host supervisor, installed next to the driver
#   OPENSHELL_CONFORMANCE_BIN     OpenShell's prebuilt openshell-conformance program
#   OPENSHELL_DIR                 a checkout of ai-openshell/openshell at the commit of the inputs
#   RESULTS_DIR                   where the JUnit report goes
#   VM_SUITE_VARIANT              standard or corporate-proxy
#   VM_SUITE_ARCHIVE              nextest archive for tests/suites/drivers/vm

set -euo pipefail

: "${OPENSHELL_DEB:?}" "${OPENSHELL_VM_DRIVER_BIN:?}" "${OPENSHELL_VM_SUPERVISOR_BIN:?}"
: "${OPENSHELL_CONFORMANCE_BIN:?}" "${OPENSHELL_DIR:?}" "${RESULTS_DIR:?}"
: "${VM_SUITE_VARIANT:?}" "${VM_SUITE_ARCHIVE:?}"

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
fixtures="$(mktemp -d /tmp/openshell-vm-fixtures-XXXXXX)"
work="$(mktemp -d)"
proxy_pid=""
suite_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../tests/suites/drivers/vm" && pwd)"

make_ca() {
  local prefix="$1" subject="$2"
  (umask 077
   openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
     -keyout "${prefix}-key.pem" -out "${prefix}.pem" -subj "/CN=${subject}" \
     -addext 'basicConstraints=critical,CA:TRUE' \
     -addext 'keyUsage=critical,keyCertSign,cRLSign')
}

diagnostics() {
  local status=$?
  if [ "$status" -ne 0 ]; then
    echo "=== openshell-gateway.service ===" || true
    journalctl --user -u openshell-gateway.service --no-pager 2>&1 | grep -v 'INFO request{' | tail -n 300 || true
    # The packaged preflight reports every failure as a malformed config; starting the gateway
    # directly reports the cause.
    if ! systemctl --user is-active --quiet openshell-gateway.service; then
      echo "=== openshell-gateway, started directly ==="
      (set -a; . "${config_dir}/gateway.env"; set +a
       OPENSHELL_LOCAL_TLS_DIR="$tls_dir" timeout 10 /usr/bin/openshell-gateway 2>&1 | tail -n 40) || true
    fi
    find "$state_dir" -name 'rootfs-console.log' 2>/dev/null | while IFS= read -r console; do
      echo "=== VM console log: ${console} ==="
      cat "$console" || true
    done
    if [ -n "$proxy_pid" ]; then
      tail -n 100 "${fixtures}/proxy.stderr" "${OPENSHELL_TEST_CORPORATE_PROXY_LOG}" || true
    fi
  fi
  if [ -n "$proxy_pid" ]; then
    kill "$proxy_pid" 2>/dev/null || true
    wait "$proxy_pid" 2>/dev/null || true
  fi
}
trap diagnostics EXIT

echo "==> Installing OpenShell's package and the VM driver"
sudo apt-get install -y --no-install-recommends "$OPENSHELL_DEB"
# The gateway launches the driver from driver_dir, and the driver prefers a native supervisor next
# to it.
driver_dir=/usr/local/libexec/openshell
sudo install -d "$driver_dir"
sudo install -m 0755 "$OPENSHELL_VM_DRIVER_BIN" "${driver_dir}/openshell-driver-vm"
sudo install -m 0755 "$OPENSHELL_VM_SUPERVISOR_BIN" "${driver_dir}/openshell-supervisor"

echo "==> Starting the user service manager"
sudo loginctl enable-linger "$USER"
sudo systemctl start "user@${uid}.service"
export XDG_RUNTIME_DIR="/run/user/${uid}"
export DBUS_SESSION_BUS_ADDRESS="unix:path=${XDG_RUNTIME_DIR}/bus"
for _ in $(seq 1 30); do
  [ -S "${XDG_RUNTIME_DIR}/bus" ] && break
  sleep 1
done
[ -S "${XDG_RUNTIME_DIR}/bus" ] || { echo "::error::The user service manager did not start." >&2; exit 1; }

echo "==> Configuring the gateway"
# The sandboxes need the gateway's CA, so generate the certificates before the gateway starts.
/usr/bin/openshell-gateway generate-certs --output-dir "$tls_dir" --server-san host.openshell.internal
mkdir -p "${config_dir}/gateway.d"
printf 'OPENSHELL_COMPUTE_DRIVER=vm\n' > "${config_dir}/gateway.env"
# The settings of OpenShell's own VM lane for a gateway-managed driver (e2e/rust/e2e-vm.sh).
cat > "${config_dir}/gateway.d/90-vm.toml" <<TOML
[openshell]
version = 2

[openshell.gateway]
guest_tls_ca = "${tls_dir}/ca.crt"

[openshell.drivers.vm]
grpc_endpoint = "https://host.openshell.internal:${GATEWAY_PORT}"
driver_dir = "${driver_dir}"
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
    make_ca "${fixtures}/additional-ca" "OpenShell test additional CA"
    export OPENSHELL_TEST_ADDITIONAL_CA_CERT="${fixtures}/additional-ca.pem"
    export OPENSHELL_TEST_ADDITIONAL_CA_KEY="${fixtures}/additional-ca-key.pem"
    cat >> "${config_dir}/gateway.d/90-vm.toml" <<TOML

[openshell.supervisor.network]
additional_ca_bundle = "${OPENSHELL_TEST_ADDITIONAL_CA_CERT}"
TOML
    ;;
  corporate-proxy)
    test_binary=vm-corporate-proxy
    proxy_port=3128
    make_ca "${fixtures}/proxy-ca" "OpenShell test corporate proxy CA"
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=${HOST_ALIAS}" \
      -keyout "${fixtures}/proxy-key.pem" -out "${fixtures}/proxy.csr"
    cat > "${fixtures}/proxy.ext" <<EOF
basicConstraints=critical,CA:FALSE
subjectAltName=DNS:${HOST_ALIAS}
extendedKeyUsage=serverAuth
keyUsage=critical,digitalSignature
subjectKeyIdentifier=hash
authorityKeyIdentifier=keyid
EOF
    openssl x509 -req -in "${fixtures}/proxy.csr" -CA "${fixtures}/proxy-ca.pem" \
      -CAkey "${fixtures}/proxy-ca-key.pem" -CAcreateserial -days 2 \
      -extfile "${fixtures}/proxy.ext" -out "${fixtures}/proxy.pem"
    cat "${fixtures}/proxy.pem" "${fixtures}/proxy-ca.pem" > "${fixtures}/proxy-chain.pem"
    (umask 077; printf 'openshell-test:%s\n' "$(openssl rand -hex 16)" > "${fixtures}/auth")

    export OPENSHELL_TEST_CORPORATE_PROXY_URL="https://${HOST_ALIAS}:${proxy_port}"
    export OPENSHELL_TEST_CORPORATE_PROXY_CA_CERT="${fixtures}/proxy-ca.pem"
    export OPENSHELL_TEST_CORPORATE_PROXY_BYPASS_PORT=39443
    export OPENSHELL_TEST_CORPORATE_PROXY_LOG="${fixtures}/connect.jsonl"
    touch "$OPENSHELL_TEST_CORPORATE_PROXY_LOG"
    /usr/bin/python3 "${OPENSHELL_DIR}/tests/tmachine/ansible/roles/corporate_proxy/files/corporate-proxy.py" \
      --listen 127.0.0.1 --port "$proxy_port" --cert "${fixtures}/proxy-chain.pem" \
      --key "${fixtures}/proxy-key.pem" --auth-file "${fixtures}/auth" \
      --log "$OPENSHELL_TEST_CORPORATE_PROXY_LOG" > "${fixtures}/proxy.stderr" 2>&1 &
    proxy_pid=$!
    for _ in $(seq 1 30); do
      grep -q 'corporate proxy listening' "${fixtures}/proxy.stderr" && break
      sleep 1
    done
    grep -q 'corporate proxy listening' "${fixtures}/proxy.stderr"
    cat >> "${config_dir}/gateway.d/90-vm.toml" <<TOML
https_proxy = "${OPENSHELL_TEST_CORPORATE_PROXY_URL}"
proxy_auth_file = "${fixtures}/auth"
proxy_ca_bundle = "${OPENSHELL_TEST_CORPORATE_PROXY_CA_CERT}"
no_proxy = "${HOST_ALIAS}:${OPENSHELL_TEST_CORPORATE_PROXY_BYPASS_PORT}"
TOML
    ;;
  *)
    echo "Unknown VM_SUITE_VARIANT: ${VM_SUITE_VARIANT}" >&2
    exit 1
    ;;
esac

echo "==> Starting the gateway"
systemctl --user daemon-reload
systemctl --user start openshell-gateway.service
for _ in $(seq 1 60); do
  (exec 3<>"/dev/tcp/127.0.0.1/${GATEWAY_PORT}") 2>/dev/null && break
  sleep 1
done
openshell gateway add "https://127.0.0.1:${GATEWAY_PORT}" --local --name "$GATEWAY_NAME"

export OPENSHELL_GATEWAY="$GATEWAY_NAME"
export OPENSHELL_BIN=/usr/bin/openshell
export OPENSHELL_TEST_PYTHON_IMAGE="$PYTHON_IMAGE"
# Simultaneous VM launches crash a fresh gateway (ai-openshell/openshell#5902), as in OpenShell's
# own VM lane: run the tests one at a time.
export NEXTEST_TEST_THREADS=1
# Cold sandbox VMs take about 15 s after image preparation; allow for slower runners.
export OPENSHELL_PROVISION_TIMEOUT=180
"$OPENSHELL_CONFORMANCE_BIN" ready
mkdir -p "$RESULTS_DIR"
nextest_config="${OPENSHELL_DIR}/tests/runner/src/program-nextest.toml"
status=0
if [ "$VM_SUITE_VARIANT" = standard ]; then
  echo "==> Running OpenShell's conformance suite against the VM driver"
  OPENSHELL_TEST_UNSUPPORTED="$("${OPENSHELL_DIR}/tasks/scripts/suite-unsupported.sh" vm)"
  "$OPENSHELL_CONFORMANCE_BIN" nextest-metadata "$work"
  OPENSHELL_TEST_UNSUPPORTED="$OPENSHELL_TEST_UNSUPPORTED" cargo-nextest nextest run \
    --cargo-metadata "${work}/cargo-metadata.json" \
    --binaries-metadata "${work}/binaries-metadata.json" \
    --config-file "$nextest_config" --profile openshell --no-tests fail || status=$?
  if [ -f "${work}/target/nextest/openshell/junit.xml" ]; then
    mv "${work}/target/nextest/openshell/junit.xml" "${RESULTS_DIR}/conformance-vm.xml"
  fi
fi

echo "==> Running the VM driver suite (${VM_SUITE_VARIANT})"
mkdir -p "${work}/suite"
cargo-nextest nextest run \
  --archive-file "$VM_SUITE_ARCHIVE" --workspace-remap "$suite_dir" \
  --extract-to "${work}/suite" --config-file "$nextest_config" \
  --profile openshell --no-tests fail -E "binary(=${test_binary})" || status=$?
if [ -f "${work}/suite/target/nextest/openshell/junit.xml" ]; then
  mv "${work}/suite/target/nextest/openshell/junit.xml" "${RESULTS_DIR}/vm-${VM_SUITE_VARIANT}.xml"
fi
exit "$status"
