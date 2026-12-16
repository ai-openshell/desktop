// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Header check for the guest kernel formats libkrun can boot.
//!
//! This file is compiled into the crate and `include`d by `build.rs` through
//! `#[path]`, so the build-time check on an embedded kernel and the runtime
//! check on a kernel file cannot diverge. It uses only `std`, and takes the
//! architecture as a parameter because the build script runs on the host.

use std::io::{self, Error, ErrorKind::InvalidData};

/// Reads exactly `buf.len()` bytes at the given offset.
pub type ReadAt<'a> = &'a dyn Fn(&mut [u8], u64) -> io::Result<()>;

/// Checks that a kernel is in the format libkrun boots for `arch`
/// (`std::env::consts::ARCH` spelling): a bzImage with a gzip payload on
/// `x86_64`, an uncompressed `Image` on aarch64.
pub fn check_kernel_format(arch: &str, read_at: ReadAt<'_>) -> io::Result<()> {
    match arch {
        "x86_64" => check_x86_64(read_at),
        "aarch64" => check_aarch64(read_at),
        other => Err(Error::new(
            InvalidData,
            format!("no guest kernel format is defined for {other}"),
        )),
    }
}

fn check_x86_64(read_at: ReadAt<'_>) -> io::Result<()> {
    // Linux x86 boot protocol: payload_offset is relative to the protected-mode
    // kernel, after the boot sector and setup_sects (zero historically means four).
    let mut header = [0; 0x24c];
    read_at(&mut header, 0)?;
    if &header[0x202..0x206] != b"HdrS" {
        return Err(Error::new(InvalidData, "expected an x86_64 Linux bzImage"));
    }
    let setup_sects = match header[0x1f1] {
        0 => 4,
        n => u64::from(n),
    };
    let offset = u32::from_le_bytes(header[0x248..0x24c].try_into().unwrap());
    let mut magic = [0; 3];
    read_at(&mut magic, (setup_sects + 1) * 512 + u64::from(offset))?;
    if magic != [0x1f, 0x8b, 0x08] {
        return Err(Error::new(
            InvalidData,
            "expected a gzip-compressed bzImage payload (CONFIG_KERNEL_GZIP=y)",
        ));
    }
    Ok(())
}

fn check_aarch64(read_at: ReadAt<'_>) -> io::Result<()> {
    let mut magic = [0; 4];
    read_at(&mut magic, 0x38)?;
    if &magic != b"ARM\x64" {
        return Err(Error::new(
            InvalidData,
            "expected an uncompressed arm64 Linux Image",
        ));
    }
    Ok(())
}

/// Runs [`check_kernel_format`] over an in-memory kernel.
pub fn check_kernel_bytes(arch: &str, bytes: &[u8]) -> io::Result<()> {
    check_kernel_format(arch, &|buf, offset| {
        let start = usize::try_from(offset)
            .ok()
            .filter(|start| {
                start
                    .checked_add(buf.len())
                    .is_some_and(|end| end <= bytes.len())
            })
            .ok_or_else(|| Error::from(io::ErrorKind::UnexpectedEof))?;
        buf.copy_from_slice(&bytes[start..start + buf.len()]);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bzimage(payload_magic: [u8; 3]) -> Vec<u8> {
        let mut image = vec![0u8; 2048];
        image[0x1f1] = 1;
        image[0x202..0x206].copy_from_slice(b"HdrS");
        image[0x248..0x24c].copy_from_slice(&32u32.to_le_bytes());
        // (setup_sects + 1) * 512 + payload_offset
        image[1056..1059].copy_from_slice(&payload_magic);
        image
    }

    #[test]
    fn x86_64_checks_gzip_at_the_declared_payload_offset() {
        check_kernel_bytes("x86_64", &bzimage([0x1f, 0x8b, 0x08])).unwrap();
        let error = check_kernel_bytes("x86_64", &bzimage([0x28, 0xb5, 0x2f])).unwrap_err();
        assert!(error.to_string().contains("gzip"), "{error}");
        let error = check_kernel_bytes("x86_64", &[0u8; 2048]).unwrap_err();
        assert!(error.to_string().contains("bzImage"), "{error}");
    }

    #[test]
    fn aarch64_requires_the_arm64_image_magic() {
        let mut image = vec![0u8; 128];
        assert!(check_kernel_bytes("aarch64", &image).is_err());
        image[0x38..0x3c].copy_from_slice(b"ARM\x64");
        check_kernel_bytes("aarch64", &image).unwrap();
        // A bzImage is the wrong format for aarch64, and vice versa.
        assert!(check_kernel_bytes("aarch64", &bzimage([0x1f, 0x8b, 0x08])).is_err());
        assert!(check_kernel_bytes("x86_64", &image).is_err());
    }

    #[test]
    fn short_files_and_unknown_architectures_are_rejected() {
        assert!(check_kernel_bytes("x86_64", &[0u8; 16]).is_err());
        assert!(check_kernel_bytes("riscv64", &[0u8; 4096]).is_err());
    }
}
