// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use testkit::{Context, ResultExt as _, ensure};

/// The guest boots from overlayfs and leaves the private TLS key on the host.
#[testkit::test]
async fn root_uses_overlayfs_without_a_guest_tls_key(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("vm").await?;
    let sandbox = cx
        .sandbox("ovl")
        .command(["sleep", "infinity"])
        .create_ready()
        .await?;
    sandbox
        .exec(["stat", "-f", "-c", "%T", "/"])
        .await?
        .success()?
        .expect_stdout("overlayfs\n")?;
    // The managed VM uses host-side TLS; no private key belongs in the guest.
    sandbox
        .exec(["test", "!", "-e", "/opt/openshell/tls/tls.key"])
        .await?
        .success()
        .context("the VM guest must not receive the TLS key")?;
    Ok(())
}

/// The guest can read both shares and create files in the writable share.
/// The rootless libkrun driver and workload share the test user's UID/GID.
#[testkit::test]
async fn virtiofs_bind_mounts_round_trip_writes_and_enforce_read_only(
    cx: &mut Context,
) -> testkit::Result {
    cx.expect_compute_driver("vm").await?;
    let writable = tempfile::tempdir()?;
    let readonly = tempfile::tempdir()?;
    for path in [writable.path(), readonly.path()] {
        fs::write(path.join("input.txt"), "host-bind-ok")?;
    }
    fs::write(writable.path().join("output.txt"), "")?;
    let config = serde_json::json!({
        "vm": {
            "mounts": [
                {
                    "type": "bind",
                    "source": writable.path(),
                    "target": "/sandbox/share",
                    "read_only": false
                },
                {
                    "source": readonly.path(),
                    "target": "/sandbox/read-only"
                }
            ]
        }
    });
    let sandbox = cx
        .sandbox("bind")
        .command(["sleep", "infinity"])
        .driver_config(config)
        .create_ready()
        .await?;
    sandbox
        .exec([
            "sh",
            "-ec",
            r#"
test "$(cat /sandbox/share/input.txt)" = host-bind-ok
test "$(cat /sandbox/read-only/input.txt)" = host-bind-ok
printf sandbox-bind-ok > /sandbox/share/output.txt
printf sandbox-created > /sandbox/share/created.txt
mkdir /sandbox/share/created-dir
printf sandbox-nested > /sandbox/share/created-dir/nested.txt
if (printf x > /sandbox/read-only/input.txt) 2>/dev/null; then
    echo "read-only share accepted a write"
    exit 1
fi
"#,
        ])
        .await?
        .success()?;
    sandbox.delete().await?;

    for (path, expected) in [
        ("output.txt", "sandbox-bind-ok"),
        ("created.txt", "sandbox-created"),
        ("created-dir/nested.txt", "sandbox-nested"),
    ] {
        let actual = fs::read_to_string(writable.path().join(path)).context(path)?;
        ensure!(
            actual == expected,
            "{path}: expected {expected}, got {actual}"
        );
    }
    ensure!(
        fs::read_to_string(readonly.path().join("input.txt"))? == "host-bind-ok",
        "the read-only share changed"
    );
    Ok(())
}

/// The VM stages the configured destination CA beside its state, without
/// writing it to the guest overlay or serial console.
#[testkit::test]
async fn additional_ca_is_staged_on_the_host_only(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("vm").await?;
    let state = PathBuf::from(testkit::required_env(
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
    let state = state.join("sandboxes").join(sandbox.id());
    let staged = state.join("additional-ca.crt");
    ensure!(
        fs::read(&staged).context(staged.display())? == fs::read(&ca).context(&ca)?,
        "host-staged CA differs from the source CA"
    );

    let overlay = state.join("overlay.ext4");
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
    let console = state.join("rootfs-console.log");
    ensure!(
        !fs::read_to_string(&console)
            .context(console.display())?
            .contains("-----BEGIN CERTIFICATE-----"),
        "the VM serial console disclosed certificate material"
    );
    Ok(())
}
