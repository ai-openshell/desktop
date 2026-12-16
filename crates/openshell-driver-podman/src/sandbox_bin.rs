// SPDX-License-Identifier: Apache-2.0

//! Staging of the operator's `sandbox_runtime_path` binary.

use std::path::{Path, PathBuf};

use openshell_core::driver_utils::{
    supervisor_cache_path_with_base, validate_linux_elf_binary, write_cache_binary_atomic,
};
use sha2::{Digest, Sha256};

/// Copy the binary at `source` into the driver cache under `cache_base`,
/// keyed by its SHA-256, and return the copy's path.
///
/// Sandboxes mount the copy, not `source`: the mount is relabelled on `SELinux`
/// hosts, and rootless Podman cannot relabel a file the operator installed
/// outside its own data directory.
pub fn stage_sandbox_bin(cache_base: &Path, source: &Path) -> Result<PathBuf, String> {
    validate_linux_elf_binary(source)?;
    let bytes = std::fs::read(source).map_err(|error| {
        format!(
            "failed to read sandbox binary '{}': {error}",
            source.display()
        )
    })?;
    let digest = format!("host-sha256:{:x}", Sha256::digest(&bytes));
    let staged = supervisor_cache_path_with_base(cache_base, "podman-sandbox", &digest);
    if !staged.is_file() || !std::fs::read(&staged).is_ok_and(|cached| cached == bytes) {
        write_cache_binary_atomic(&staged, &bytes)?;
    }
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn the_binary_is_copied_into_the_cache_and_staging_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let source = write(dir.path(), "openshell-sandbox", b"\x7fELFone");
        let cache = dir.path().join("cache");

        let staged = stage_sandbox_bin(&cache, &source).unwrap();

        assert!(staged.starts_with(cache.join("openshell/podman-sandbox")));
        assert_eq!(std::fs::read(&staged).unwrap(), b"\x7fELFone");
        assert_eq!(stage_sandbox_bin(&cache, &source).unwrap(), staged);
    }

    #[test]
    fn staging_repairs_a_cached_binary_with_different_contents() {
        let dir = tempfile::tempdir().unwrap();
        let source = write(dir.path(), "openshell-sandbox", b"\x7fELFone");
        let staged = stage_sandbox_bin(dir.path(), &source).unwrap();
        std::fs::write(&staged, b"\x7fELFtwo").unwrap();

        let restaged = stage_sandbox_bin(dir.path(), &source).unwrap();

        assert_eq!(restaged, staged);
        assert_eq!(std::fs::read(restaged).unwrap(), b"\x7fELFone");
    }

    #[test]
    fn different_binaries_are_staged_at_different_paths() {
        let dir = tempfile::tempdir().unwrap();
        let one = write(dir.path(), "one", b"\x7fELFone");
        let two = write(dir.path(), "two", b"\x7fELFtwo");

        assert_ne!(
            stage_sandbox_bin(dir.path(), &one).unwrap(),
            stage_sandbox_bin(dir.path(), &two).unwrap()
        );
    }

    #[test]
    fn a_missing_or_non_elf_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let script = write(dir.path(), "script", b"#!/bin/sh\n");

        let error = stage_sandbox_bin(dir.path(), &script).unwrap_err();
        assert!(error.contains("not a Linux ELF executable"), "{error}");
        let error = stage_sandbox_bin(dir.path(), &dir.path().join("absent")).unwrap_err();
        assert!(error.contains("absent"), "{error}");
    }
}
