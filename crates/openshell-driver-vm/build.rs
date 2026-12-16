// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Build script for openshell-driver-vm.
//!
//! This crate embeds the sandbox, host supervisor, guest init and umoci it
//! needs to assemble and boot guest root filesystems. It can also embed a guest
//! kernel from an optional `kernel.zst`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::{env, fs};

use sha2::{Digest, Sha256};

// Shared with the runtime so the build-time and runtime kernel checks agree.
#[path = "src/kernel_format.rs"]
mod kernel_format;

const ARTIFACTS: [&str; 4] = [
    "openshell-sandbox.zst",
    "openshell-supervisor.zst",
    "openshell-vm-init.zst",
    "umoci.zst",
];

/// Optional: when absent or empty the driver embeds no kernel and needs
/// `kernel_path` at runtime.
const KERNEL_ARTIFACT: &str = "kernel.zst";
const KERNEL_DIGEST_FILE: &str = "kernel.sha256";

fn main() {
    if env::var_os("CARGO_FEATURE_COMPUTE_DRIVER").is_none() {
        return;
    }

    println!("cargo:rerun-if-env-changed=OPENSHELL_VM_RUNTIME_COMPRESSED_DIR");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));

    let Ok(dir) = env::var("OPENSHELL_VM_RUNTIME_COMPRESSED_DIR") else {
        println!(
            "cargo:warning=Building with stub VM resources. Set OPENSHELL_VM_RUNTIME_COMPRESSED_DIR to the directory of .zst files listed in crates/openshell-driver-vm/runtime/README.md."
        );
        generate_stub_resources(&out_dir);
        write_no_kernel(&out_dir);
        return;
    };
    println!("cargo:rerun-if-changed={dir}");
    let compressed_dir = PathBuf::from(dir);

    assert!(
        compressed_dir.is_dir(),
        "OPENSHELL_VM_RUNTIME_COMPRESSED_DIR is not a directory: {}",
        compressed_dir.display()
    );

    for name in ARTIFACTS {
        let src_path = compressed_dir.join(name);
        println!("cargo:rerun-if-changed={}", src_path.display());
        let metadata = fs::metadata(&src_path).unwrap_or_else(|e| {
            panic!(
                "Required compressed artifact unavailable: {}: {e}",
                src_path.display()
            )
        });
        assert!(
            metadata.is_file(),
            "Required compressed artifact is not a file: {}",
            src_path.display()
        );
        assert!(
            metadata.len() != 0,
            "Required compressed artifact is empty: {}",
            src_path.display()
        );
    }

    for name in ARTIFACTS {
        let src_path = compressed_dir.join(name);
        let dst_path = out_dir.join(name);

        if dst_path.exists() {
            let _ = fs::remove_file(&dst_path);
        }
        fs::copy(&src_path, &dst_path).unwrap_or_else(|e| {
            panic!(
                "Failed to copy {} to {}: {}",
                src_path.display(),
                dst_path.display(),
                e
            )
        });
        let size = fs::metadata(&dst_path).map_or(0, |m| m.len());
        println!("cargo:warning=Embedded {name}: {size} bytes");
    }

    embed_optional_kernel(&compressed_dir, &out_dir);
}

fn write_no_kernel(out_dir: &Path) {
    for name in [KERNEL_ARTIFACT, KERNEL_DIGEST_FILE] {
        fs::write(out_dir.join(name), b"")
            .unwrap_or_else(|e| panic!("Failed to write stub {name}: {e}"));
    }
}

/// Embed `kernel.zst` if present and non-empty, after checking that it is a
/// kernel libkrun can boot on the target architecture.
fn embed_optional_kernel(compressed_dir: &Path, out_dir: &Path) {
    let src_path = compressed_dir.join(KERNEL_ARTIFACT);
    println!("cargo:rerun-if-changed={}", src_path.display());
    write_no_kernel(out_dir);
    match fs::metadata(&src_path) {
        Ok(metadata) if metadata.is_file() && metadata.len() != 0 => {}
        _ => {
            println!("cargo:warning=No {KERNEL_ARTIFACT}; kernel_path is required at runtime.");
            return;
        }
    }

    let compressed = fs::read(&src_path)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", src_path.display()));
    let kernel = zstd::decode_all(compressed.as_slice())
        .unwrap_or_else(|e| panic!("{} is not valid zstd: {e}", src_path.display()));
    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("CARGO_CFG_TARGET_ARCH not set");
    kernel_format::check_kernel_bytes(&arch, &kernel).unwrap_or_else(|e| {
        panic!(
            "{} is not a guest kernel libkrun can boot on {arch}: {e}",
            src_path.display()
        )
    });

    let digest = Sha256::digest(&kernel)
        .iter()
        .fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        });
    fs::write(out_dir.join(KERNEL_ARTIFACT), &compressed)
        .unwrap_or_else(|e| panic!("Failed to embed {}: {e}", src_path.display()));
    fs::write(out_dir.join(KERNEL_DIGEST_FILE), &digest)
        .unwrap_or_else(|e| panic!("Failed to write {KERNEL_DIGEST_FILE}: {e}"));
    println!(
        "cargo:warning=Embedded {KERNEL_ARTIFACT}: {} bytes, sha256 {digest}",
        compressed.len()
    );
}

fn generate_stub_resources(out_dir: &Path) {
    for name in ARTIFACTS {
        let path = out_dir.join(name);
        if !path.exists() {
            fs::write(&path, b"")
                .unwrap_or_else(|e| panic!("Failed to write stub {}: {}", path.display(), e));
        }
    }
}
