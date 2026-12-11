#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0

# Sourced by conformance.sh. Each fixture prints its gateway TOML to stdout
# and publishes test inputs in the caller's environment.
make_ca() {
  local prefix="$1" subject="$2"
  (umask 077
   openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
     -keyout "${prefix}-key.pem" -out "${prefix}.pem" -subj "/CN=${subject}" \
     -addext 'basicConstraints=critical,CA:TRUE' \
     -addext 'keyUsage=critical,keyCertSign,cRLSign')
}

configure_additional_ca() {
  local fixtures="$1"
  make_ca "${fixtures}/additional-ca" "OpenShell test additional CA" >&2
  export OPENSHELL_TEST_ADDITIONAL_CA_CERT="${fixtures}/additional-ca.pem"
  export OPENSHELL_TEST_ADDITIONAL_CA_KEY="${fixtures}/additional-ca-key.pem"
  cat <<TOML

[openshell.supervisor.network]
additional_ca_bundle = "${OPENSHELL_TEST_ADDITIONAL_CA_CERT}"
TOML
}

configure_corporate_proxy() {
  local fixtures="$1" proxy_port=3128 proxy_script
  # Reuse the proxy fixture that matches corporate-proxy-support at the pin.
  proxy_script="${OPENSHELL_DIR}/tests/tmachine/ansible/roles/corporate_proxy/files/corporate-proxy.py"
  if [ ! -f "$proxy_script" ]; then
    echo "::error::Corporate proxy fixture is missing from the pinned OpenShell checkout: $proxy_script" >&2
    return 1
  fi

  make_ca "${fixtures}/proxy-ca" "OpenShell test corporate proxy CA" >&2
  (umask 077
   openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=${HOST_ALIAS}" \
     -keyout "${fixtures}/proxy-key.pem" -out "${fixtures}/proxy.csr") >&2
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
    -extfile "${fixtures}/proxy.ext" -out "${fixtures}/proxy.pem" >&2
  cat "${fixtures}/proxy.pem" "${fixtures}/proxy-ca.pem" > "${fixtures}/proxy-chain.pem"
  (umask 077; printf 'openshell-test:%s\n' "$(openssl rand -hex 16)" > "${fixtures}/auth")

  export OPENSHELL_TEST_CORPORATE_PROXY_URL="https://${HOST_ALIAS}:${proxy_port}"
  export OPENSHELL_TEST_CORPORATE_PROXY_CA_CERT="${fixtures}/proxy-ca.pem"
  # Published by the shared fixture contract. Desktop only uses proxied
  # traffic; core's corporate-proxy feature suite exercises the bypass.
  export OPENSHELL_TEST_CORPORATE_PROXY_BYPASS_PORT=39443
  export OPENSHELL_TEST_CORPORATE_PROXY_LOG="${fixtures}/connect.jsonl"
  touch "$OPENSHELL_TEST_CORPORATE_PROXY_LOG"
  /usr/bin/python3 "$proxy_script" \
    --listen 127.0.0.1 --port "$proxy_port" --cert "${fixtures}/proxy-chain.pem" \
    --key "${fixtures}/proxy-key.pem" --auth-file "${fixtures}/auth" \
    --log "$OPENSHELL_TEST_CORPORATE_PROXY_LOG" > "${fixtures}/proxy.stderr" 2>&1 &
  proxy_pid=$!
  for _ in $(seq 1 30); do
    if grep -q 'corporate proxy listening' "${fixtures}/proxy.stderr"; then
      break
    fi
    kill -0 "$proxy_pid"
    sleep 1
  done
  grep -q 'corporate proxy listening' "${fixtures}/proxy.stderr"
  cat <<TOML
https_proxy = "${OPENSHELL_TEST_CORPORATE_PROXY_URL}"
proxy_auth_file = "${fixtures}/auth"
proxy_ca_bundle = "${OPENSHELL_TEST_CORPORATE_PROXY_CA_CERT}"
TOML
}
