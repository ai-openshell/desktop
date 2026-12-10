// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Embeds the commit `openshelld` was built from, as `OPENSHELLD_COMMIT`.
//!
//! CI sets `OPENSHELLD_COMMIT` to the commit it checked out, because its builds run without git
//! metadata. Otherwise the commit comes from git, and a build with neither reports `unknown`.

use std::process::Command;

/// Length the commit is shortened to.
const SHORT_COMMIT_LEN: usize = 9;

fn main() {
    println!("cargo:rerun-if-env-changed=OPENSHELLD_COMMIT");
    if let Some(head) = git_output(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo:rerun-if-changed={head}");
    }

    let commit = std::env::var("OPENSHELLD_COMMIT")
        .ok()
        .map(|commit| commit.trim().to_string())
        .filter(|commit| !commit.is_empty())
        .or_else(|| git_output(&["rev-parse", "HEAD"]))
        .map_or_else(
            || "unknown".to_string(),
            |commit| commit.chars().take(SHORT_COMMIT_LEN).collect(),
        );
    println!("cargo:rustc-env=OPENSHELLD_COMMIT={commit}");
}

fn git_output(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|output| output.trim().to_string())
        .filter(|output| !output.is_empty())
}
