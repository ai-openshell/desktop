// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Checks that a VM launcher never starts a VM for a gateway that is gone.

#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output, Stdio};

/// The smallest file that passes the driver's kernel format check.
fn write_kernel(path: &Path) {
    let mut image = [0u8; 2048];
    if cfg!(target_arch = "x86_64") {
        image[0x1f1] = 1;
        image[0x202..0x206].copy_from_slice(b"HdrS");
        image[0x248..0x24c].copy_from_slice(&32u32.to_le_bytes());
        image[1056..1059].copy_from_slice(b"\x1f\x8b\x08");
    } else {
        image[0x38..0x3c].copy_from_slice(b"ARM\x64");
    }
    std::fs::write(path, image).unwrap();
}

fn launch(dir: &Path, parent_pid: u32) -> Output {
    let kernel = dir.join("kernel");
    let disk = dir.join("disk");
    write_kernel(&kernel);
    std::fs::write(&disk, "").unwrap();
    Command::new(env!("CARGO_BIN_EXE_openshell-driver-vm"))
        .args(["--internal-run-vm", "--vm-exec", "/init"])
        .args(["--vm-parent-pid", &parent_pid.to_string()])
        .arg("--vm-kernel-image")
        .arg(&kernel)
        .arg("--vm-root-disk")
        .arg(&disk)
        .arg("--vm-overlay-disk")
        .arg(&disk)
        .arg("--vm-console-output")
        .arg(dir.join("missing/console"))
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// A subreaper can adopt the launcher before it arms its parent-death guard, so
/// having a living parent is not enough. This process stands in for one.
#[test]
fn launcher_refuses_a_parent_other_than_the_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let mut gateway = Command::new("true").spawn().unwrap();
    let gateway_pid = gateway.id();
    gateway.wait().unwrap();

    let output = launch(dir.path(), gateway_pid);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains(&format!("expected parent PID {gateway_pid}")),
        "{stderr}"
    );
}

#[test]
fn launcher_accepts_the_gateway_as_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let output = launch(dir.path(), std::process::id());
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The stand-in files cannot boot, so the launcher still fails later on.
    assert!(!output.status.success());
    assert!(!stderr.contains("expected parent PID"), "{stderr}");
}
