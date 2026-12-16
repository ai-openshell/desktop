// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Guest kernel resolution.
//!
//! `kernel_path` always wins. Without it the driver falls back to the kernel
//! embedded at build time from `kernel.zst` (see `runtime/README.md`). libkrun
//! needs a file path, so the embedded kernel is extracted once into a private
//! per-user cache directory keyed by its content hash.

use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use crate::runtime::{check_kernel_file, validate_kernel_path};

const EMBEDDED_KERNEL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kernel.zst"));
const EMBEDDED_KERNEL_SHA256: &str = include_str!(concat!(env!("OUT_DIR"), "/kernel.sha256"));

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const NO_KERNEL: &str = "no guest kernel for libkrun: set kernel_path in [openshell.drivers.vm] \
(or pass --kernel-path) to a local kernel file, or build the driver with kernel.zst in \
OPENSHELL_VM_RUNTIME_COMPRESSED_DIR to embed one";

/// A kernel compiled into the driver.
#[derive(Clone, Copy)]
struct EmbeddedKernel<'a> {
    /// zstd-compressed kernel image.
    compressed: &'a [u8],
    /// Lowercase hex SHA-256 of the decompressed kernel.
    sha256: &'a str,
}

fn embedded() -> Option<EmbeddedKernel<'static>> {
    let sha256 = EMBEDDED_KERNEL_SHA256.trim();
    (!EMBEDDED_KERNEL.is_empty() && !sha256.is_empty()).then_some(EmbeddedKernel {
        compressed: EMBEDDED_KERNEL,
        sha256,
    })
}

/// SHA-256 (lowercase hex) of the embedded guest kernel, or `None` when the
/// driver was built without one. This is the kernel's content identity.
pub fn embedded_kernel_digest() -> Option<&'static str> {
    embedded().map(|kernel| kernel.sha256)
}

/// Resolve the kernel libkrun boots: `configured` if set, else the embedded
/// kernel extracted into the cache. The kernel format is checked on every call.
pub fn resolve_kernel_path(configured: Option<&Path>) -> Result<PathBuf, String> {
    let cache_dir = if configured.is_none() && embedded().is_some() {
        default_cache_dir()?
    } else {
        PathBuf::new()
    };
    resolve(configured, embedded(), &cache_dir)
}

fn resolve(
    configured: Option<&Path>,
    embedded: Option<EmbeddedKernel<'_>>,
    cache_dir: &Path,
) -> Result<PathBuf, String> {
    if let Some(path) = configured {
        return validate_kernel_path(Some(path)).map(Path::to_path_buf);
    }
    let kernel = embedded.ok_or(NO_KERNEL)?;
    extract_embedded(kernel, cache_dir)
}

fn default_cache_dir() -> Result<PathBuf, String> {
    let home = || {
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .ok_or("cannot locate the kernel cache: HOME is not set; set kernel_path instead")
    };
    let base = if cfg!(target_os = "macos") {
        home()?.join("Library/Caches")
    } else if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        xdg
    } else {
        home()?.join(".cache")
    };
    Ok(base.join("openshell").join("vm-kernel"))
}

fn extract_embedded(kernel: EmbeddedKernel<'_>, cache_dir: &Path) -> Result<PathBuf, String> {
    let digest = kernel.sha256;
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("embedded kernel has an invalid digest: {digest}"));
    }
    prepare_cache_dir(cache_dir)?;
    let target = cache_dir.join(format!("kernel-{digest}"));

    if open_cached(&target).is_ok_and(|file| check_kernel_file(&file).is_ok()) {
        return Ok(target);
    }

    let bytes = zstd::decode_all(Cursor::new(kernel.compressed))
        .map_err(|error| format!("decompress embedded kernel: {error}"))?;
    let actual = hex(&Sha256::digest(&bytes));
    if !actual.eq_ignore_ascii_case(digest) {
        return Err(format!(
            "embedded kernel does not match its recorded digest (expected {digest}, got {actual})"
        ));
    }
    crate::kernel_format::check_kernel_bytes(std::env::consts::ARCH, &bytes)
        .map_err(|error| format!("invalid embedded kernel: {error}"))?;

    write_atomically(cache_dir, &target, &bytes)?;
    let file = open_cached(&target)
        .map_err(|error| format!("cannot read cached kernel {}: {error}", target.display()))?;
    check_kernel_file(&file)
        .map_err(|error| format!("invalid cached kernel {}: {error}", target.display()))?;
    Ok(target)
}

/// Create the cache directory (0700) and refuse one that is a symlink, not
/// ours, or not private.
fn prepare_cache_dir(dir: &Path) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder
        .create(dir)
        .map_err(|error| format!("create kernel cache {}: {error}", dir.display()))?;
    let metadata = fs::symlink_metadata(dir)
        .map_err(|error| format!("inspect kernel cache {}: {error}", dir.display()))?;
    if !metadata.is_dir() {
        return Err(format!(
            "kernel cache {} is not a directory (symlinks are not followed)",
            dir.display()
        ));
    }
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(format!(
            "kernel cache {} is owned by another user",
            dir.display()
        ));
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("restrict kernel cache {}: {error}", dir.display()))?;
    }
    Ok(())
}

/// Open a cached kernel without following symlinks; it must be a regular file.
fn open_cached(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// Write to a fresh temporary file in `dir`, then rename over `target`.
fn write_atomically(dir: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    let temporary = dir.join(format!(
        ".kernel.tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)
            .map_err(|error| format!("create {}: {error}", temporary.display()))?;
        file.write_all(bytes)
            .map_err(|error| format!("write {}: {error}", temporary.display()))?;
        file.sync_all()
            .map_err(|error| format!("sync {}: {error}", temporary.display()))?;
        fs::rename(&temporary, target).map_err(|error| {
            format!(
                "commit kernel {} to {}: {error}",
                temporary.display(),
                target.display()
            )
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kernel image that passes the header check on the build's architecture.
    fn kernel_image() -> Vec<u8> {
        let mut image = vec![0u8; 2048];
        if std::env::consts::ARCH == "x86_64" {
            image[0x1f1] = 1;
            image[0x202..0x206].copy_from_slice(b"HdrS");
            image[0x248..0x24c].copy_from_slice(&32u32.to_le_bytes());
            image[1056..1059].copy_from_slice(&[0x1f, 0x8b, 0x08]);
        } else {
            image[0x38..0x3c].copy_from_slice(b"ARM\x64");
        }
        image
    }

    struct Fixture {
        compressed: Vec<u8>,
        sha256: String,
    }

    impl Fixture {
        fn new(image: &[u8]) -> Self {
            Self {
                compressed: zstd::encode_all(image, 3).unwrap(),
                sha256: hex(&Sha256::digest(image)),
            }
        }

        fn kernel(&self) -> EmbeddedKernel<'_> {
            EmbeddedKernel {
                compressed: &self.compressed,
                sha256: &self.sha256,
            }
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn configured_path_wins_over_the_embedded_kernel() {
        let fixture = Fixture::new(&kernel_image());
        let cache = tempfile::tempdir().unwrap();
        let configured = tempfile::NamedTempFile::new().unwrap();
        fs::write(configured.path(), kernel_image()).unwrap();

        let resolved = resolve(
            Some(configured.path()),
            Some(fixture.kernel()),
            cache.path(),
        );
        assert_eq!(resolved.unwrap(), configured.path());
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);

        // A bad configured path is an error, not a silent fallback.
        let bad = cache.path().join("missing");
        let error = resolve(Some(&bad), Some(fixture.kernel()), cache.path()).unwrap_err();
        assert!(error.contains("kernel_path"), "{error}");
    }

    #[test]
    fn embedded_kernel_is_the_fallback() {
        let fixture = Fixture::new(&kernel_image());
        let cache = tempfile::tempdir().unwrap();
        let path = resolve(None, Some(fixture.kernel()), &cache.path().join("k")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), kernel_image());
        assert_eq!(
            path.file_name().unwrap().to_str().unwrap(),
            format!("kernel-{}", fixture.sha256)
        );
    }

    #[test]
    fn neither_source_names_what_the_operator_can_supply() {
        let cache = tempfile::tempdir().unwrap();
        let error = resolve(None, None, cache.path()).unwrap_err();
        assert!(error.contains("kernel_path"), "{error}");
        assert!(error.contains("kernel.zst"), "{error}");
    }

    #[test]
    fn extraction_is_private_atomic_and_reused() {
        let fixture = Fixture::new(&kernel_image());
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let path = extract_embedded(fixture.kernel(), &cache).unwrap();
        assert_eq!(mode(&cache), 0o700);
        assert_eq!(mode(&path), 0o600);
        // No temporary files are left behind.
        let names: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");

        // A second call reuses the cached file rather than rewriting it.
        let inode = fs::metadata(&path).unwrap().ino();
        assert_eq!(extract_embedded(fixture.kernel(), &cache).unwrap(), path);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);

        // A loose cache directory is tightened.
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).unwrap();
        extract_embedded(fixture.kernel(), &cache).unwrap();
        assert_eq!(mode(&cache), 0o700);
    }

    #[test]
    fn a_corrupt_cached_kernel_is_replaced() {
        let fixture = Fixture::new(&kernel_image());
        let cache = tempfile::tempdir().unwrap();
        let path = extract_embedded(fixture.kernel(), cache.path()).unwrap();
        fs::write(&path, vec![0u8; 2048]).unwrap();
        extract_embedded(fixture.kernel(), cache.path()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), kernel_image());
    }

    #[test]
    fn a_digest_mismatch_is_rejected_and_nothing_is_cached() {
        let mut fixture = Fixture::new(&kernel_image());
        fixture.sha256 = "0".repeat(64);
        let cache = tempfile::tempdir().unwrap();
        let error = extract_embedded(fixture.kernel(), cache.path()).unwrap_err();
        assert!(error.contains("digest"), "{error}");
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_kernel_with_the_wrong_format_is_rejected() {
        let fixture = Fixture::new(&[0u8; 2048]);
        let cache = tempfile::tempdir().unwrap();
        let error = extract_embedded(fixture.kernel(), cache.path()).unwrap_err();
        assert!(error.contains("invalid embedded kernel"), "{error}");
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn symlinks_are_not_followed() {
        let fixture = Fixture::new(&kernel_image());
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let error = extract_embedded(fixture.kernel(), &link).unwrap_err();
        assert!(error.contains("not a directory"), "{error}");

        // A symlink planted at the cache file name is replaced, not followed.
        let cache = root.path().join("cache");
        let path = extract_embedded(fixture.kernel(), &cache).unwrap();
        let victim = root.path().join("victim");
        fs::write(&victim, b"keep").unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        extract_embedded(fixture.kernel(), &cache).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
    }

    #[test]
    fn digest_matches_the_embedded_kernel_presence() {
        // Test builds use stub resources unless a runtime directory is set.
        match embedded_kernel_digest() {
            None => assert!(EMBEDDED_KERNEL.is_empty()),
            Some(digest) => assert_eq!(digest.len(), 64),
        }
    }
}
