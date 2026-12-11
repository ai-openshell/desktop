// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;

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
