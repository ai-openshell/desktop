// SPDX-License-Identifier: Apache-2.0

//! Hook a desktop driver uses to run its sandboxes on one shared supervisor
//! instead of starting a supervisor per sandbox.
//!
//! The driver keeps building everything it builds for a dedicated supervisor
//! (TLS material, runtime descriptor, auth bundle, main-process spec) and the
//! sandbox runtime keeps dialing a per-sandbox Unix socket. `openshelld`
//! implements this trait: it registers the sandbox with the shared supervisor
//! and serves the socket, so the drivers need no gateway or supervisor types.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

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

    /// Place `launch` on the shared supervisor and serve its runtime socket at
    /// `socket_path`, atomically replacing any earlier generation of the same
    /// sandbox. Fails before the workload needs it, for example when the pool
    /// is full.
    fn launch<'a>(
        &'a self,
        launch: SharedLaunch,
        socket_path: &'a Path,
    ) -> SharedSupervisorFuture<'a, ()>;

    /// Stop supervising `sandbox_id` and stop serving its socket. The socket
    /// directory stays so a stopped sandbox can start again.
    fn withdraw(&self, sandbox_id: &str);

    /// Withdraw a deleted sandbox and remove its socket directory if present.
    fn forget(&self, sandbox_id: &str);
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

/// Atomically write `contents` to `path` with mode `0600` using a unique
/// sibling staging file and `fsync`.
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
}
