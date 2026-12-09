// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use testkit::{Context, ResultExt as _, ensure};

/// The VM stages the configured destination CA beside its state, without
/// writing it to the guest overlay or serial console.
#[testkit::test]
async fn additional_ca_is_staged_on_the_host_only(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("vm").await?;
    let state_dir = PathBuf::from(testkit::required_env(
        "OPENSHELL_TEST_VM_STATE_DIR",
        "the VM driver's host state directory",
    )?);
    let ca = testkit::required_env(
        "OPENSHELL_TEST_ADDITIONAL_CA_CERT",
        "the provisioned additional CA certificate",
    )?;
    let sandbox = cx
        .sandbox("ca")
        .command(["sleep", "infinity"])
        .create_ready()
        .await?;
    let sandbox_dir = state_dir.join("sandboxes").join(sandbox.id());
    let staged = sandbox_dir.join("additional-ca.crt");
    // The provisioner generates a single, already-normalized PEM certificate.
    ensure!(
        fs::read(&staged).context(staged.display())? == fs::read(&ca).context(&ca)?,
        "host-staged CA differs from the source CA"
    );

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
