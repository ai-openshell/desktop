// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use corporate_proxy_support::{Auth, CorporateProxy, Outcome};
use host_server_support::{HttpRecorder, TEST_HOST, TestCa};
use testkit::policy::{self, Endpoint as _};
use testkit::{Context, PYTHON_BINARIES, ensure};

fn main() -> std::process::ExitCode {
    testkit::main()
}

/// The VM's host-side supervisor sends a loopback address for the host
/// alias and authenticates to the HTTPS proxy.
#[testkit::test]
async fn proxy_connect_normalizes_the_vm_host_alias_to_loopback(
    cx: &mut Context,
) -> testkit::Result {
    cx.expect_compute_driver("vm").await?;
    let proxy = CorporateProxy::from_env()?;
    let marker = format!("vm-proxy-{}", cx.run_id());
    let identity = TestCa::new()?.leaf(&[TEST_HOST])?;
    let upstream = HttpRecorder::builder()
        .tls(&identity)
        .start(marker.clone())
        .await?;

    let mut policy = policy::base();
    let endpoint = policy::allow(
        &mut policy,
        "vm_host",
        TEST_HOST,
        upstream.port,
        PYTHON_BINARIES,
    )
    .tls_skip();
    endpoint.allowed_ips = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "fc00::/7"]
        .map(String::from)
        .to_vec();

    let cursor = proxy.log_cursor()?;
    let sandbox = cx.python_sandbox("proxy", policy).create_ready().await?;
    // The host supervisor must authenticate the HTTPS proxy. The workload
    // skips verification of the separate, intercepted upstream TLS session.
    let url = format!("https://{TEST_HOST}:{}/", upstream.port);
    let result = sandbox
        .poll_exec(
            "response through the VM host supervisor's corporate proxy",
            Duration::from_secs(30),
            [
                "python3",
                "-c",
                "import ssl, sys, urllib.request; \
                 ctx = ssl._create_unverified_context(); \
                 print(urllib.request.urlopen(sys.argv[1], context=ctx, timeout=5).read().decode())",
                &url,
            ],
            |output| output.exit_code == 0,
        )
        .await?;
    result.expect_stdout(&format!("{marker}\n"))?;

    let connects = proxy.connects_to(&cursor, upstream.port)?;
    ensure!(
        connects.iter().any(|connect| {
            connect.host() == "127.0.0.1"
                && connect.auth == Auth::Ok
                && connect.result == Outcome::Intercepted
        }),
        "expected an authenticated CONNECT to 127.0.0.1:{}, got {connects:?}",
        upstream.port
    );
    Ok(())
}
