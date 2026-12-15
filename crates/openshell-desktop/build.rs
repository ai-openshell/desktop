// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

fn main() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
    println!("cargo:rerun-if-changed={path}");
    let lockfile = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read workspace lockfile {path}: {err}"));
    if let Some(rev) = core_revision(&lockfile) {
        println!("cargo:rustc-env=OPENSHELL_DESKTOP_CORE_REV={rev}");
    }
}

/// The commit of the `openshell-server` Git source in a Cargo lockfile.
///
/// Returns `None` when the package has no Git source, as with a local path.
fn core_revision(lockfile: &str) -> Option<&str> {
    let server = lockfile.split("[[package]]").find(|package| {
        package
            .lines()
            .any(|line| line == "name = \"openshell-server\"")
    })?;
    let source = server
        .lines()
        .find_map(|line| line.strip_prefix("source = \"git+"))?;
    let (_, commit) = source.strip_suffix('"')?.rsplit_once('#')?;
    Some(commit)
}
