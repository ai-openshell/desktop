// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use host_server_support::{HttpRecorder, TEST_HOST, TestCa, allow_host};
use testkit::policy::{self, Access, Endpoint as _};
use testkit::{Context, ResultExt as _, ensure};

/// The host supervisor uses the configured destination CA without writing
/// it to the guest overlay or serial console.
#[testkit::test]
async fn additional_ca_stays_on_the_host(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("vm").await?;
    let state_dir = PathBuf::from(testkit::required_env(
        "OPENSHELL_TEST_VM_STATE_DIR",
        "the VM driver's host state directory",
    )?);
    let identity = TestCa::from_env()?.leaf(&[TEST_HOST])?;
    let body = format!("vm-additional-ca-{}", cx.run_id());
    let server = HttpRecorder::start_tls(&identity, &body).await?;
    let mut policy = policy::base();
    allow_host(&mut policy, "additional_ca", server.port)
        .rest(Access::Full)
        .enforce()
        .path("/**");
    let sandbox = cx.python_sandbox("ca", policy).create_ready().await?;
    // Shared supervisors receive the CA directly; dedicated supervisors
    // stage it in a host file. A verified request exercises either path.
    let url = format!("https://{TEST_HOST}:{}/", server.port);
    sandbox
        .poll_exec(
            "HTTPS response from a server signed by the additional CA",
            Duration::from_secs(30),
            [
                "python3",
                "-c",
                "import sys, urllib.request; \
                 sys.stdout.buffer.write(urllib.request.urlopen(sys.argv[1], timeout=5).read())",
                &url,
            ],
            |output| output.exit_code == 0,
        )
        .await?
        .expect_stdout(&body)?;

    let sandbox_dir = state_dir.join("sandboxes").join(sandbox.id());
    let overlay = sandbox_dir.join("overlay.ext4");
    for path in [
        "/upper/etc/openshell-tls/additional-ca.crt",
        "/etc/openshell-tls/additional-ca.crt",
    ] {
        let output = Command::new("debugfs")
            .args(["-R", &format!("stat {path}")])
            .arg(&overlay)
            .output()
            .context("inspect the VM overlay with debugfs")?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        // debugfs can exit zero on errors. Require its specific missing-inode
        // diagnostic so an unreadable or invalid filesystem cannot pass.
        ensure!(
            output.status.success()
                && stderr.contains("File not found by ext2_lookup")
                && !String::from_utf8_lossy(&output.stdout).contains("Inode:"),
            "expected {path} to be absent from {}:\n{}\n{stderr}",
            overlay.display(),
            String::from_utf8_lossy(&output.stdout)
        );
    }
    let console = sandbox_dir.join("rootfs-console.log");
    ensure!(
        !fs::read_to_string(&console)
            .context(console.display())?
            .contains("-----BEGIN CERTIFICATE-----"),
        "the VM serial console disclosed certificate material"
    );
    Ok(())
}
