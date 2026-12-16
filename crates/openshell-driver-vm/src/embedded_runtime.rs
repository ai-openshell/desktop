// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Embedded libkrun runtime resources for the VM driver.

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod resources {
    pub const LIBKRUN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libkrun.dylib.zst"));
    pub const LIBKRUNFW: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libkrunfw.5.dylib.zst"));
    pub const LIBKRUN_NAME: &str = "libkrun.dylib";
    pub const LIBKRUNFW_NAME: &str = "libkrunfw.5.dylib";
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod resources {
    pub const LIBKRUN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libkrun.so.zst"));
    pub const LIBKRUNFW: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libkrunfw.so.5.zst"));
    pub const LIBKRUN_NAME: &str = "libkrun.so";
    pub const LIBKRUNFW_NAME: &str = "libkrunfw.so.5";
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod resources {
    pub const LIBKRUN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libkrun.so.zst"));
    pub const LIBKRUNFW: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libkrunfw.so.5.zst"));
    pub const LIBKRUN_NAME: &str = "libkrun.so";
    pub const LIBKRUNFW_NAME: &str = "libkrunfw.so.5";
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64"),
)))]
mod resources {
    pub const LIBKRUN: &[u8] = &[];
    pub const LIBKRUNFW: &[u8] = &[];
    pub const LIBKRUN_NAME: &str = "libkrun";
    pub const LIBKRUNFW_NAME: &str = "libkrunfw";
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn ensure_runtime_extracted() -> Result<PathBuf, String> {
    if resources::LIBKRUN.is_empty() {
        return Err(
            "VM runtime not embedded for this platform. Supported: macOS ARM64, Linux ARM64, Linux x86_64"
                .to_string(),
        );
    }

    let base = runtime_cache_base()?;
    ensure_runtime_extracted_in(
        &base,
        &runtime_cache_key(),
        resources::LIBKRUN,
        resources::LIBKRUNFW,
    )
}

fn ensure_runtime_extracted_in(
    base: &Path,
    cache_key: &str,
    libkrun_zst: &[u8],
    libkrunfw_zst: &[u8],
) -> Result<PathBuf, String> {
    let cache_dir = base.join(cache_key);
    let version_marker = cache_dir.join(".version");

    if version_marker.exists()
        && let Ok(cached_key) = fs::read_to_string(&version_marker)
        && cached_key.trim() == cache_key
        && validate_runtime_dir(&cache_dir).is_ok()
    {
        return Ok(cache_dir);
    }

    fs::create_dir_all(base)
        .map_err(|e| format!("create runtime cache base {}: {e}", base.display()))?;

    // Stage the full runtime pair, alias, and marker inside a per-process
    // temporary directory and publish it with a single directory rename so an
    // interrupted extraction never leaves a mixed libkrun/libkrunfw cache.
    let staging_dir = base.join(format!(".{cache_key}.tmp.{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging_dir);
    fs::create_dir_all(&staging_dir)
        .map_err(|e| format!("create runtime staging {}: {e}", staging_dir.display()))?;

    let populate = (|| -> Result<(), String> {
        extract_resource(libkrun_zst, &staging_dir.join(resources::LIBKRUN_NAME))?;
        extract_resource(libkrunfw_zst, &staging_dir.join(resources::LIBKRUNFW_NAME))?;

        #[cfg(target_os = "macos")]
        {
            let unversioned = staging_dir.join("libkrunfw.dylib");
            if !unversioned.exists() {
                std::os::unix::fs::symlink(resources::LIBKRUNFW_NAME, &unversioned)
                    .map_err(|e| format!("symlink {}: {e}", unversioned.display()))?;
            }
        }

        fs::write(staging_dir.join(".version"), cache_key)
            .map_err(|e| format!("write runtime marker {}: {e}", staging_dir.display()))?;
        Ok(())
    })();

    if let Err(err) = populate {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    if let Err(err) = fs::rename(&staging_dir, &cache_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        // Another launcher may have published the same content-keyed pair
        // concurrently; accept it if it passes validation.
        if version_marker.exists()
            && let Ok(cached_key) = fs::read_to_string(&version_marker)
            && cached_key.trim() == cache_key
            && validate_runtime_dir(&cache_dir).is_ok()
        {
            return Ok(cache_dir);
        }
        return Err(format!(
            "publish runtime cache {}: {err}",
            cache_dir.display()
        ));
    }

    let _ = cleanup_old_versions_in(base, &cache_dir);
    Ok(cache_dir)
}

pub fn validate_runtime_dir(dir: &Path) -> Result<(), String> {
    let libkrun = dir.join(resources::LIBKRUN_NAME);
    let libkrunfw = dir.join(resources::LIBKRUNFW_NAME);
    for path in [&libkrun, &libkrunfw] {
        if !path.is_file() {
            return Err(format!("missing runtime file: {}", path.display()));
        }
        let size = fs::metadata(path).map_or(0, |m| m.len());
        if size == 0 {
            return Err(format!("runtime file is empty (stub): {}", path.display()));
        }
    }

    Ok(())
}

/// Verify that the `libkrunfw` firmware in `dir` embeds kernel BTF with BPF
/// LSM hooks (`CONFIG_DEBUG_INFO_BTF=y` and `CONFIG_BPF_LSM=y`), which
/// `--privileged` VM sandboxes require to seal guest PID 1.
pub fn validate_privileged_firmware(dir: &Path) -> Result<(), String> {
    let libkrunfw = dir.join(resources::LIBKRUNFW_NAME);
    let bytes = fs::read(&libkrunfw)
        .map_err(|e| format!("read VM firmware {}: {e}", libkrunfw.display()))?;
    if firmware_has_bpf_lsm_btf(&bytes) {
        return Ok(());
    }
    Err(format!(
        "VM firmware {} does not contain vmlinux BTF with BPF LSM hooks required for --privileged sandboxes; \
         rebuild the VM runtime with `mise run vm:setup` or point OPENSHELL_VM_RUNTIME_DIR at a BPF LSM + BTF runtime",
        libkrunfw.display()
    ))
}

fn firmware_has_bpf_lsm_btf(bytes: &[u8]) -> bool {
    // Little-endian BTF v1 header prefix: magic=0xeb9f, version=1, flags=0, hdr_len=24.
    const BTF_HDR_PREFIX: [u8; 8] = [0x9f, 0xeb, 0x01, 0x00, 0x18, 0x00, 0x00, 0x00];
    const BTF_HDR_LEN: usize = 24;
    const REQUIRED_HOOKS: [&[u8]; 2] = [b"\0bpf_lsm_bpf\0", b"\0bpf_lsm_file_open\0"];

    let mut offset = 0;
    while let Some(rel) = bytes[offset..]
        .windows(BTF_HDR_PREFIX.len())
        .position(|w| w == BTF_HDR_PREFIX)
    {
        let start = offset + rel;
        offset = start + 4;
        if start + BTF_HDR_LEN > bytes.len() {
            break;
        }
        let read_u32 = |at: usize| -> usize {
            u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes")) as usize
        };
        let type_off = read_u32(start + 8);
        let type_len = read_u32(start + 12);
        let str_off = read_u32(start + 16);
        let str_len = read_u32(start + 20);
        if type_len == 0 || str_len == 0 || str_off < type_off.saturating_add(type_len) {
            continue;
        }
        let Some(str_start) = start
            .checked_add(BTF_HDR_LEN)
            .and_then(|v| v.checked_add(str_off))
        else {
            continue;
        };
        let Some(str_end) = str_start.checked_add(str_len) else {
            continue;
        };
        if str_end > bytes.len() {
            continue;
        }
        let strtab = &bytes[str_start..str_end];
        if REQUIRED_HOOKS
            .iter()
            .all(|needle| strtab.windows(needle.len()).any(|w| w == *needle))
        {
            return true;
        }
    }
    false
}

fn runtime_cache_key() -> String {
    let mut fp: u64 = 0;
    for (index, chunk) in [resources::LIBKRUN, resources::LIBKRUNFW]
        .into_iter()
        .enumerate()
    {
        let sample = &chunk[..chunk.len().min(64)];
        let mut word: u64 = 0;
        for (offset, byte) in sample.iter().enumerate() {
            word ^= u64::from(*byte) << ((offset % 8) * 8);
        }
        let index_u32 = u32::try_from(index).unwrap_or(u32::MAX);
        fp ^= word.rotate_left(index_u32 * 13 + 7);
        fp ^= (chunk.len() as u64).rotate_left(index_u32 * 17 + 3);
    }
    format!("{VERSION}-{fp:016x}")
}

fn runtime_cache_base() -> Result<PathBuf, String> {
    let base =
        openshell_core::paths::xdg_data_dir().map_err(|e| format!("resolve XDG data dir: {e}"))?;
    Ok(base.join("openshell").join("vm-runtime"))
}

fn cleanup_old_versions_in(base: &Path, current_dir: &Path) -> Result<(), String> {
    if !base.exists() {
        return Ok(());
    }

    let entries = fs::read_dir(base).map_err(|e| format!("read {}: {e}", base.display()))?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let is_tmp = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'));
        if !is_tmp && path.is_dir() && !current_dir.starts_with(&path) && path != current_dir {
            let _ = fs::remove_dir_all(&path);
        }
    }
    Ok(())
}

fn extract_resource(compressed: &[u8], dest: &Path) -> Result<(), String> {
    if compressed.is_empty() {
        return Err(format!("embedded resource is empty: {}", dest.display()));
    }

    let decompressed =
        zstd::decode_all(compressed).map_err(|e| format!("decompress {}: {e}", dest.display()))?;
    fs::write(dest, decompressed).map_err(|e| format!("write {}: {e}", dest.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zstd_compress(data: &[u8]) -> Vec<u8> {
        zstd::encode_all(data, 1).expect("compress fixture")
    }

    #[test]
    fn ensure_runtime_extracted_in_preserves_existing_pair_on_failed_replacement() {
        let base = tempfile::tempdir().unwrap();
        let krun_a = zstd_compress(b"libkrun-set-A");
        let fw_a = zstd_compress(b"libkrunfw-set-A");
        let dir_a = ensure_runtime_extracted_in(base.path(), "0.0.0-aaaa", &krun_a, &fw_a)
            .expect("publish set A");
        assert_eq!(
            fs::read(dir_a.join(resources::LIBKRUN_NAME)).unwrap(),
            b"libkrun-set-A"
        );
        assert_eq!(
            fs::read(dir_a.join(resources::LIBKRUNFW_NAME)).unwrap(),
            b"libkrunfw-set-A"
        );

        // Simulate a replacement failure after extracting libkrun B: libkrunfw B
        // is corrupt zstd, so set B fails to publish.
        let krun_b = zstd_compress(b"libkrun-set-B");
        let err = ensure_runtime_extracted_in(base.path(), "0.0.0-bbbb", &krun_b, b"not-zstd")
            .expect_err("corrupt set B must fail");
        assert!(err.contains("decompress"));

        // Looking up set A still returns both unmodified A artifacts.
        let dir_a_again = ensure_runtime_extracted_in(base.path(), "0.0.0-aaaa", &krun_a, &fw_a)
            .expect("set A remains intact");
        assert_eq!(dir_a_again, dir_a);
        assert_eq!(
            fs::read(dir_a_again.join(resources::LIBKRUN_NAME)).unwrap(),
            b"libkrun-set-A"
        );
        assert_eq!(
            fs::read(dir_a_again.join(resources::LIBKRUNFW_NAME)).unwrap(),
            b"libkrunfw-set-A"
        );
    }

    #[test]
    fn validate_privileged_firmware_accepts_bpf_lsm_btf_and_rejects_missing_btf() {
        let dir = tempfile::tempdir().unwrap();
        let fw_path = dir.path().join(resources::LIBKRUNFW_NAME);

        // Firmware without BTF is rejected with remediation guidance.
        fs::write(&fw_path, b"old-firmware-without-btf").unwrap();
        let err = validate_privileged_firmware(dir.path())
            .expect_err("firmware lacking BTF must be rejected");
        assert!(err.contains("vmlinux BTF"));
        assert!(err.contains("mise run vm:setup"));

        // Firmware with valid vmlinux BTF containing BPF LSM hook names passes.
        let strtab = b"\0bpf_lsm_bpf\0bpf_lsm_file_open\0";
        let type_section = [0u8; 16];
        let mut blob = Vec::new();
        blob.extend_from_slice(b"kernel-prefix");
        blob.extend_from_slice(&0xeb9f_u16.to_le_bytes());
        blob.push(1); // version
        blob.push(0); // flags
        blob.extend_from_slice(&24_u32.to_le_bytes()); // hdr_len
        blob.extend_from_slice(&0_u32.to_le_bytes()); // type_off
        let type_len = u32::try_from(type_section.len()).unwrap();
        let str_len = u32::try_from(strtab.len()).unwrap();
        blob.extend_from_slice(&type_len.to_le_bytes());
        blob.extend_from_slice(&type_len.to_le_bytes()); // str_off
        blob.extend_from_slice(&str_len.to_le_bytes());
        blob.extend_from_slice(&type_section);
        blob.extend_from_slice(strtab);
        fs::write(&fw_path, &blob).unwrap();

        validate_privileged_firmware(dir.path())
            .expect("firmware containing BPF LSM BTF must be accepted");
    }
}
