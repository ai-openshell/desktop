// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Rootfs import needs Docker on the test host to export the base image.

use std::fs::{self, File};
use std::process::Command;

use testkit::{Context, ResultExt as _, ensure};

const MARKER: &str = "rootfs-tar-e2e-marker";
const MARKER_PATH: &str = "etc/openshell-rootfs-marker.txt";

fn host_command(command: &mut Command) -> testkit::Result<String> {
    let output = command.output().context(format!("run {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?} exited with {}:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The CLI accepts plain and gzip-compressed flat rootfs tar archives.
#[testkit::test]
async fn sandbox_from_plain_and_gzipped_rootfs_tar(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("vm").await?;
    let dir = tempfile::tempdir()?;
    let plain = dir.path().join("rootfs.tar");
    let compressed = dir.path().join("rootfs.tar.gz");

    // Docker is only a host tool here. Export the test image without running
    // a container or building another image.
    let container =
        host_command(Command::new("docker").args(["create", &testkit::base_image(), "true"]))?;
    let exported = host_command(
        Command::new("docker")
            .args(["export", "-o"])
            .arg(&plain)
            .arg(&container),
    );
    let removed = host_command(Command::new("docker").args(["rm", &container]));
    exported?;
    removed?;

    fs::create_dir(dir.path().join("etc"))?;
    fs::write(dir.path().join(MARKER_PATH), MARKER)?;
    host_command(Command::new("tar").current_dir(dir.path()).args([
        "-rf",
        "rootfs.tar",
        MARKER_PATH,
    ]))?;
    host_command(
        Command::new("gzip")
            .arg("-c")
            .arg(&plain)
            .stdout(File::create(&compressed)?),
    )?;

    for (suffix, archive) in [("tar", plain), ("gzip", compressed)] {
        let (output, sandbox) = cx
            .cli_sandbox(suffix)
            .image(archive.to_string_lossy())
            .command(["cat", &format!("/{MARKER_PATH}")])
            .run_sandbox()
            .await?;
        let output = output.success()?.output();
        ensure!(
            output.contains(MARKER),
            "{} did not supply the marker file:\n{output}",
            archive.display()
        );
        sandbox.delete().await?;
    }
    Ok(())
}
