// SPDX-License-Identifier: Apache-2.0

//! Staging of the operator's `sandbox_runtime_path` binary.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use openshell_core::driver_utils::{
    supervisor_cache_path_with_base, validate_linux_elf_binary, write_cache_binary_atomic,
};
use sha2::{Digest, Sha256};

/// The operator's sandbox binary, copied into the driver cache.
///
/// Sandboxes mount the copy, not the source: the mount is relabelled on
/// `SELinux` hosts, and rootless Podman cannot relabel a file the operator
/// installed outside its own data directory. The driver keeps the bytes it read
/// at startup so it can put the copy back if host cleanup removes or alters it.
/// Replacing the source file still needs a driver restart.
#[derive(Clone)]
pub struct StagedSandboxBin {
    path: PathBuf,
    bytes: Arc<Vec<u8>>,
}

impl StagedSandboxBin {
    /// Copy the binary at `source` into the driver cache under `cache_base`,
    /// keyed by its SHA-256.
    pub fn stage(cache_base: &Path, source: &Path) -> Result<Self, String> {
        validate_linux_elf_binary(source)?;
        let bytes = std::fs::read(source).map_err(|error| {
            format!(
                "failed to read sandbox binary '{}': {error}",
                source.display()
            )
        })?;
        let digest = format!("host-sha256:{:x}", Sha256::digest(&bytes));
        let staged = Self {
            path: supervisor_cache_path_with_base(cache_base, "podman-sandbox", &digest),
            bytes: Arc::new(bytes),
        };
        staged.ensure_staged()?;
        Ok(staged)
    }

    /// The path sandboxes mount.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write the startup bytes back if the copy is missing or differs from
    /// them. The write is atomic, so a concurrent mount never sees a partial
    /// file.
    pub fn ensure_staged(&self) -> Result<(), String> {
        if !self.path.is_file()
            || !std::fs::read(&self.path).is_ok_and(|cached| cached == *self.bytes)
        {
            write_cache_binary_atomic(&self.path, &self.bytes)?;
        }
        Ok(())
    }

    /// A real staged copy in a directory that lives as long as the test
    /// process, for driver tests that go through the create path.
    #[cfg(test)]
    pub fn for_test() -> Self {
        let dir = tempfile::tempdir().expect("create a staging directory");
        let source = dir.path().join("openshell-sandbox");
        std::fs::write(&source, b"\x7fELFtest").expect("write the test sandbox binary");
        let staged = Self::stage(dir.path(), &source).expect("stage the test sandbox binary");
        std::mem::forget(dir);
        staged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn stage_sandbox_bin(cache_base: &Path, source: &Path) -> Result<PathBuf, String> {
        StagedSandboxBin::stage(cache_base, source).map(|staged| staged.path().to_path_buf())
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

    #[test]
    fn a_removed_staged_copy_is_restored_from_the_startup_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let source = write(dir.path(), "openshell-sandbox", b"\x7fELFone");
        let staged = StagedSandboxBin::stage(dir.path(), &source).unwrap();
        std::fs::remove_file(staged.path()).unwrap();

        staged.ensure_staged().unwrap();

        assert_eq!(std::fs::read(staged.path()).unwrap(), b"\x7fELFone");
    }

    #[test]
    fn an_altered_staged_copy_is_restored() {
        let dir = tempfile::tempdir().unwrap();
        let source = write(dir.path(), "openshell-sandbox", b"\x7fELFone");
        let staged = StagedSandboxBin::stage(dir.path(), &source).unwrap();
        std::fs::write(staged.path(), b"\x7fELFaltered").unwrap();

        staged.ensure_staged().unwrap();

        assert_eq!(std::fs::read(staged.path()).unwrap(), b"\x7fELFone");
    }

    #[test]
    fn restoring_uses_the_startup_bytes_not_a_replaced_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = write(dir.path(), "openshell-sandbox", b"\x7fELFone");
        let staged = StagedSandboxBin::stage(dir.path(), &source).unwrap();
        std::fs::write(&source, b"\x7fELFnew").unwrap();
        std::fs::remove_file(staged.path()).unwrap();

        staged.ensure_staged().unwrap();

        // Selecting new contents still takes a driver restart.
        assert_eq!(std::fs::read(staged.path()).unwrap(), b"\x7fELFone");
    }

    #[test]
    fn an_intact_staged_copy_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let source = write(dir.path(), "openshell-sandbox", b"\x7fELFone");
        let staged = StagedSandboxBin::stage(dir.path(), &source).unwrap();
        let before = std::fs::metadata(staged.path())
            .unwrap()
            .modified()
            .unwrap();

        staged.ensure_staged().unwrap();

        let after = std::fs::metadata(staged.path())
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(before, after);
    }
}
