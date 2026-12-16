// SPDX-License-Identifier: Apache-2.0

//! Hook a desktop driver uses to run its sandboxes on one shared supervisor
//! instead of starting a supervisor per sandbox.
//!
//! The driver keeps building everything it builds for a dedicated supervisor
//! (TLS material, runtime descriptor, auth bundle, main-process spec) and the
//! sandbox runtime keeps dialing its control endpoint (a per-sandbox Unix
//! socket for containers and libkrun VMs, or a guest-scoped host vsock port
//! for QEMU VMs). `openshelld` implements this trait: it registers the sandbox
//! with the shared supervisor and serves the control endpoint, so the drivers
//! need no gateway or supervisor types.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use openshell_core::jwt::SupervisorAuthBundle;
use openshell_sandbox_backend::boundary_protocol::SandboxRuntimeDescriptor;

/// Failure returned by [`SharedSupervisor`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedSupervisorError {
    /// The sandbox identifier cannot safely name a host path.
    InvalidSandboxId(String),
    /// The sandbox registration material failed validation.
    InvalidRegistration(String),
    /// The shared supervisor could not place or serve the sandbox right now.
    Unavailable(String),
    /// An unexpected host-side failure occurred.
    Internal(String),
}

impl fmt::Display for SharedSupervisorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSandboxId(message)
            | Self::InvalidRegistration(message)
            | Self::Unavailable(message)
            | Self::Internal(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SharedSupervisorError {}

/// Boxed future returned by [`SharedSupervisor`].
pub type SharedSupervisorFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, SharedSupervisorError>> + Send + 'a>>;

/// Host-side control endpoint `openshelld` serves on behalf of the shared
/// supervisor for one sandbox generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SharedControlEndpoint {
    /// Per-sandbox Unix domain socket (Docker, Podman, libkrun).
    Unix(PathBuf),
    /// Host `AF_VSOCK` port restricted to connections from `guest_cid` (QEMU).
    #[cfg(target_os = "linux")]
    Vsock { guest_cid: u32, port: u32 },
}

/// One sandbox generation to place on the shared supervisor.
pub struct SharedLaunch {
    pub sandbox_id: String,
    pub sandbox_name: String,
    /// The descriptor the driver would hand a dedicated supervisor. Its
    /// transport is replaced with the shared supervisor's routed transport.
    pub runtime_descriptor: SandboxRuntimeDescriptor,
    /// Gateway credentials for exactly this generation.
    pub auth: SupervisorAuthBundle,
    /// Encoded `MainProcessConfig` for the workload's main process.
    pub main_process_spec: String,
    pub workdir: Option<String>,
    /// Workload image, recorded in the sandbox's OCSF events.
    pub container_image: String,
}

impl fmt::Debug for SharedLaunch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedLaunch")
            .field("sandbox_id", &self.sandbox_id)
            .field("sandbox_name", &self.sandbox_name)
            .finish_non_exhaustive()
    }
}

/// A shared supervisor that a desktop driver places its sandboxes on.
pub trait SharedSupervisor: Send + Sync + fmt::Debug {
    /// Expected host directory for `sandbox_id`'s runtime socket. Pure path
    /// computation with no filesystem side effects, suitable for read-only
    /// admission checks.
    fn socket_dir(&self, sandbox_id: &str) -> Result<PathBuf, SharedSupervisorError>;

    /// Create and set permissions on `sandbox_id`'s runtime socket directory
    /// for drivers that bind-mount it into the sandbox.
    fn prepare_socket_dir(&self, sandbox_id: &str) -> Result<PathBuf, SharedSupervisorError>;

    /// Place `launch` on the shared supervisor and serve its runtime control
    /// endpoint, atomically replacing any earlier generation of the same
    /// sandbox. Fails before the workload needs it, for example when the pool
    /// is full.
    fn launch(
        &self,
        launch: SharedLaunch,
        endpoint: SharedControlEndpoint,
    ) -> SharedSupervisorFuture<'_, ()>;

    /// Stop supervising `sandbox_id` and stop serving its control endpoint.
    /// The socket directory stays so a stopped sandbox can start again.
    fn withdraw(&self, sandbox_id: &str);

    /// Stop supervising `sandbox_id` and wait up to `grace` for orderly
    /// teardown while keeping its control endpoint open, then stop serving the
    /// endpoint. Returns `true` when teardown completed within `grace`.
    fn withdraw_within(
        &self,
        sandbox_id: &str,
        _grace: Duration,
    ) -> SharedSupervisorFuture<'_, bool> {
        self.withdraw(sandbox_id);
        Box::pin(async { Ok(true) })
    }

    /// Withdraw a deleted sandbox and remove its socket directory if present.
    fn forget(&self, sandbox_id: &str);
}

/// Directory name under `$XDG_RUNTIME_DIR` (or fallback temp root) for the
/// desktop shared supervisor's state and per-sandbox sockets.
pub const SHARED_SUPERVISOR_STATE_DIR_NAME: &str = "os-s";
/// Maximum byte length of the shared supervisor runtime state root.
///
/// Worst-case suffix below the root is `/s/<36-byte-uuid>/control.sock`
/// (52 bytes) or `/p/i/rt-<32-hex>/ssh.sock` (49 bytes), keeping every Unix
/// socket path below Linux's 108-byte `sun_path` limit.
pub const MAX_SHARED_SOCKET_ROOT_BYTES: usize = 50;

/// Expected default host socket directory for `sandbox_id` when the desktop
/// shared supervisor uses its standard state root.
#[cfg(unix)]
pub fn default_shared_socket_dir(sandbox_id: &str) -> Result<PathBuf, SharedSupervisorError> {
    let root = runtime_state_root_bounded(
        SHARED_SUPERVISOR_STATE_DIR_NAME,
        Some(MAX_SHARED_SOCKET_ROOT_BYTES),
    );
    validated_sandbox_path(&root.join("s"), sandbox_id)
}

/// Resolve `root.join(sandbox_id)` after checking that `sandbox_id` is a
/// single, non-hidden path component.
pub fn validated_sandbox_path(
    root: &Path,
    sandbox_id: &str,
) -> Result<PathBuf, SharedSupervisorError> {
    if sandbox_id.is_empty()
        || sandbox_id.contains(['/', '\\', '\0'])
        || sandbox_id.starts_with('.')
    {
        return Err(SharedSupervisorError::InvalidSandboxId(format!(
            "invalid sandbox ID {sandbox_id:?}"
        )));
    }
    Ok(root.join(sandbox_id))
}

/// Per-user runtime state directory under `$XDG_RUNTIME_DIR/<name>`.
///
/// Falls back to a short UID-scoped temp path when `$XDG_RUNTIME_DIR` is unset,
/// or when `max_bytes` is `Some(limit)` and the candidate exceeds `limit` (to
/// keep nested Unix socket paths below the 108-byte `sun_path` limit).
#[cfg(unix)]
#[must_use]
pub fn runtime_state_root(name: &str) -> PathBuf {
    runtime_state_root_bounded(name, None)
}

/// Like [`runtime_state_root`], falling back to `/tmp/<name>-<uid>` when
/// `$XDG_RUNTIME_DIR/<name>` would exceed `max_bytes`.
#[cfg(unix)]
#[must_use]
pub fn runtime_state_root_bounded(name: &str, max_bytes: Option<usize>) -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        let candidate = PathBuf::from(dir).join(name);
        if max_bytes.is_none_or(|limit| candidate.as_os_str().len() <= limit) {
            return candidate;
        }
    }
    let uid = nix::unistd::Uid::current().as_raw();
    let fallback = std::env::temp_dir().join(format!("{name}-{uid}"));
    if max_bytes.is_none_or(|limit| fallback.as_os_str().len() <= limit) {
        return fallback;
    }
    PathBuf::from(format!("/tmp/{name}-{uid}"))
}

/// Create `path` (and missing parents) and explicitly enforce `mode`
/// regardless of process umask, rejecting symlinks and foreign-owned
/// directories before changing permissions.
#[cfg(unix)]
pub fn ensure_dir_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    ensure_dir_mode_for_uid(path, mode, nix::unistd::Uid::current().as_raw())
}

/// Verify that `path` is an existing non-symlink directory owned by the
/// current user without modifying it.
#[cfg(unix)]
pub fn validate_owned_dir(path: &Path) -> std::io::Result<()> {
    validate_owned_dir_for_uid(path, nix::unistd::Uid::current().as_raw()).map(|_| ())
}

/// Prepare a daemon-owned runtime state root directory with `mode`.
///
/// Prefers a trusted per-user parent (`$XDG_RUNTIME_DIR`, or
/// `$XDG_STATE_HOME` / `$HOME/.local/state` when `max_bytes` is `None`) before
/// falling back to a shared temp directory.
///
/// When falling back to a shared temp parent, foreign-owned entries or
/// symlinks at the predictable UID-scoped path are rejected without modifying
/// them and an atomically created private directory is used instead.
#[cfg(unix)]
pub fn prepare_runtime_state_root(
    name: &str,
    mode: u32,
    max_bytes: Option<usize>,
) -> std::io::Result<PathBuf> {
    let xdg_runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from);
    let state_parent = if max_bytes.is_none() {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|dir| !dir.is_empty())
            .map(|dir| PathBuf::from(dir).join("openshell"))
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|dir| !dir.is_empty())
                    .map(|dir| PathBuf::from(dir).join(".local/state/openshell"))
            })
    } else {
        None
    };
    prepare_runtime_state_root_with(
        name,
        mode,
        max_bytes,
        xdg_runtime.as_deref(),
        state_parent.as_deref(),
        &std::env::temp_dir(),
        nix::unistd::Uid::current().as_raw(),
    )
}

#[cfg(unix)]
fn prepare_runtime_state_root_with(
    name: &str,
    mode: u32,
    max_bytes: Option<usize>,
    xdg_runtime: Option<&Path>,
    state_parent: Option<&Path>,
    temp_dir: &Path,
    expected_uid: u32,
) -> std::io::Result<PathBuf> {
    if let Some(dir) = xdg_runtime {
        let candidate = dir.join(name);
        if max_bytes.is_none_or(|limit| candidate.as_os_str().len() <= limit)
            && validate_owned_dir_for_uid(dir, expected_uid).is_ok()
        {
            ensure_dir_mode_for_uid(&candidate, mode, expected_uid)?;
            return Ok(candidate);
        }
    }

    if max_bytes.is_none()
        && let Some(parent) = state_parent
        && ensure_dir_mode_for_uid(parent, 0o700, expected_uid).is_ok()
    {
        let candidate = parent.join(name);
        ensure_dir_mode_for_uid(&candidate, mode, expected_uid)?;
        return Ok(candidate);
    }

    let predictable_name = format!("{name}-{expected_uid}");
    let base = {
        let candidate = temp_dir.join(&predictable_name);
        if max_bytes.is_none_or(|limit| candidate.as_os_str().len() <= limit) {
            temp_dir
        } else {
            Path::new("/tmp")
        }
    };

    let predictable = base.join(&predictable_name);
    if ensure_dir_mode_for_uid(&predictable, mode, expected_uid).is_ok() {
        return Ok(predictable);
    }

    create_private_temp_dir(base, name, expected_uid, mode, max_bytes)
}

#[cfg(unix)]
fn create_private_temp_dir(
    base: &Path,
    name: &str,
    expected_uid: u32,
    mode: u32,
    max_bytes: Option<usize>,
) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt as _;

    for _ in 0..16 {
        let suffix = random_u32();
        let candidate = base.join(format!("{name}-{expected_uid}-{suffix:08x}"));
        if let Some(limit) = max_bytes
            && candidate.as_os_str().len() > limit
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "private fallback state root {} exceeds {limit}-byte limit",
                    candidate.display()
                ),
            ));
        }
        match std::fs::DirBuilder::new().mode(mode).create(&candidate) {
            Ok(()) => {
                let dir = validate_owned_dir_for_uid(&candidate, expected_uid)?;
                fchmod_dir(&dir, mode)?;
                return Ok(candidate);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "could not allocate a private state root under {}",
            base.display()
        ),
    ))
}

#[cfg(unix)]
fn random_u32() -> u32 {
    use std::hash::{BuildHasher as _, Hasher as _};
    use std::io::Read as _;

    let mut bytes = [0_u8; 4];
    if let Ok(mut urandom) = std::fs::File::open("/dev/urandom")
        && urandom.read_exact(&mut bytes).is_ok()
    {
        return u32::from_ne_bytes(bytes);
    }
    let hasher = std::collections::hash_map::RandomState::new().build_hasher();
    #[allow(clippy::cast_possible_truncation)]
    {
        hasher.finish() as u32
    }
}

#[cfg(unix)]
fn validate_owned_dir_for_uid(path: &Path, expected_uid: u32) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    use nix::fcntl::OFlag;

    let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(path)
        .map_err(
            |error| match error.raw_os_error().map(nix::errno::Errno::from_raw) {
                Some(nix::errno::Errno::ELOOP) => std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to use symlinked state directory {}",
                        path.display()
                    ),
                ),
                Some(nix::errno::Errno::ENOTDIR) => std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("state path is not a directory: {}", path.display()),
                ),
                _ => error,
            },
        )?;
    let meta = file.metadata()?;
    if meta.uid() != expected_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "state directory {} is owned by uid {}, expected {expected_uid}",
                path.display(),
                meta.uid()
            ),
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn fchmod_dir(dir: &std::fs::File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    dir.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(unix)]
fn ensure_dir_mode_for_uid(path: &Path, mode: u32, expected_uid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;

    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to use symlinked state directory {}",
                        path.display()
                    ),
                ));
            }
            if !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("state path is not a directory: {}", path.display()),
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && matches!(
                    std::fs::symlink_metadata(parent),
                    Err(ref err) if err.kind() == std::io::ErrorKind::NotFound
                )
            {
                ensure_dir_mode_for_uid(parent, 0o700, expected_uid)?;
            }
            match std::fs::DirBuilder::new().mode(mode).create(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    }

    let dir = validate_owned_dir_for_uid(path, expected_uid)?;
    fchmod_dir(&dir, mode)
}

/// Atomically write `contents` to `path` with mode `0600` using a unique
/// sibling staging file and `fsync`, validating directory ownership and
/// rejecting symlinks before writing.
#[cfg(unix)]
pub fn write_private_file_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path has no parent directory: {}", path.display()),
        )
    })?;
    validate_owned_dir(parent)?;
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing to overwrite symlinked private file {}",
                path.display()
            ),
        ));
    }
    let file_name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("private");
    let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging = parent.join(format!(".{file_name}.{}.{nonce}.tmp", std::process::id()));

    let write_result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)?;
        // Enforce 0600 explicitly regardless of process umask.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&staging, path)
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    write_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validated_sandbox_path_rejects_traversal_and_hidden_names() {
        let root = Path::new("/run/openshell/sock");
        assert_eq!(
            validated_sandbox_path(root, "sb-123").unwrap(),
            PathBuf::from("/run/openshell/sock/sb-123")
        );
        for bad in ["", ".", "..", ".hidden", "a/b", "a\\b", "a\0b"] {
            assert!(
                matches!(
                    validated_sandbox_path(root, bad),
                    Err(SharedSupervisorError::InvalidSandboxId(_))
                ),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_private_file_atomic_sets_0600_and_replaces_cleanly() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "openshell-private-file-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("secret.json");

        write_private_file_atomic(&target, b"first").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        write_private_file_atomic(&target, b"second").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_dir_mode_rejects_symlinks_and_foreign_ownership_before_chmod() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let base = std::env::temp_dir().join(format!(
            "openshell-state-dir-validation-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // Symlinked state root must be rejected without modifying target permissions.
        let target = base.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = base.join("link");
        symlink(&target, &link).unwrap();

        assert!(ensure_dir_mode(&link, 0o711).is_err());
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o700,
            "chmod must not follow a symlinked state root"
        );
        assert!(write_private_file_atomic(&link.join("token"), b"secret").is_err());
        assert!(!target.join("token").exists());

        // Foreign ownership must be rejected before chmod.
        let owned = base.join("owned");
        std::fs::create_dir(&owned).unwrap();
        std::fs::set_permissions(&owned, std::fs::Permissions::from_mode(0o700)).unwrap();
        let foreign_uid = nix::unistd::Uid::current().as_raw().wrapping_add(1);
        let err = ensure_dir_mode_for_uid(&owned, 0o711, foreign_uid).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            std::fs::metadata(&owned).unwrap().permissions().mode() & 0o777,
            0o700,
            "chmod must not run on a foreign-owned directory"
        );

        // Daemon-owned directory is accepted and its mode is enforced.
        ensure_dir_mode(&owned, 0o711).unwrap();
        assert_eq!(
            std::fs::metadata(&owned).unwrap().permissions().mode() & 0o777,
            0o711
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn prepare_runtime_state_root_allocates_private_fallback_when_predictable_path_is_squatted() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let base =
            std::env::temp_dir().join(format!("openshell-state-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let uid = nix::unistd::Uid::current().as_raw();
        let target = base.join("victim");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let squatted = base.join(format!("os-s-{uid}"));
        symlink(&target, &squatted).unwrap();

        let prepared =
            prepare_runtime_state_root_with("os-s", 0o711, None, None, None, &base, uid).unwrap();
        assert_ne!(prepared, squatted);
        assert!(prepared.starts_with(&base));
        assert_eq!(
            std::fs::metadata(&prepared).unwrap().permissions().mode() & 0o777,
            0o711
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o700,
            "squatted symlink target must remain untouched"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
