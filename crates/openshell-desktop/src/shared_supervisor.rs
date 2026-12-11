// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Managed child-process multi-tenant shared supervisor host for `openshelld`.
//!
//! Execs the current `openshelld` binary in a fresh address space with
//! `_OPENSHELLD_INTERNAL_SHARED_SUPERVISOR=1` (no CLI subcommand) and streams
//! both the launch configuration and rotating gateway-minted supervisor JWTs
//! over an inherited `stdin` pipe (zero credential files on disk). Running the
//! shared supervisor in its own OS process isolates its memory from the
//! gateway's address space (CA private key, JWT signing key) while keeping a
//! single binary and a single systemd unit. Desktop drivers bind-mount only the
//! socket directory into `network_mode=none` sandboxes, so sandboxes speak only
//! the generation-pinned Sandbox Protocol and never connect directly to the
//! gateway.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use openshell_core::{Error, Result};
use openshell_supervisor_control::{SharedSupervision, SupervisorCredential};
use tokio::io::AsyncWriteExt as _;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::watch;
use tracing::{info, warn};

const CHILD_RESTART_BACKOFF: Duration = Duration::from_secs(1);
const SOCKET_READY_TIMEOUT: Duration = Duration::from_secs(5);
const SOCKET_READY_POLL: Duration = Duration::from_millis(25);

/// Running managed child-process multi-tenant shared supervisor host.
pub struct DesktopSharedSupervisor {
    socket_dir: PathBuf,
    socket_path: PathBuf,
    stop: watch::Sender<bool>,
}

impl Drop for DesktopSharedSupervisor {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

struct ChildLaunchSpec {
    exe: PathBuf,
    gateway_endpoint: String,
    socket_path: PathBuf,
    instance_root: PathBuf,
    tls_ca_path: Option<PathBuf>,
}

impl ChildLaunchSpec {
    async fn spawn(
        &self,
        initial_credential: Option<&SupervisorCredential>,
    ) -> std::io::Result<(Child, ChildStdin)> {
        let mut command = Command::new(&self.exe);
        command
            .env(crate::INTERNAL_SHARED_SUPERVISOR_ENV, "1")
            .stdin(Stdio::piped())
            .kill_on_drop(true);
        if let Some(ca_path) = &self.tls_ca_path {
            command.env(openshell_core::sandbox_env::TLS_CA, ca_path);
        }
        let mut child = command.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("missing piped stdin on shared supervisor"))?;
        let log_level = std::env::var(openshell_core::sandbox_env::LOG_LEVEL)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "info".to_string());
        let payload = crate::supervisor::SharedSupervisorBootstrap {
            gateway_endpoint: self.gateway_endpoint.clone(),
            runtime_socket: self.socket_path.clone(),
            instance_root: self.instance_root.clone(),
            log_level,
        };
        write_json_line(&mut stdin, &payload).await?;
        if let Some(credential) = initial_credential {
            write_token_update(&mut stdin, credential).await?;
        }
        Ok((child, stdin))
    }
}

impl DesktopSharedSupervisor {
    /// Start the memory-isolated shared supervisor child process bound to a
    /// Unix domain socket and attach it to the local gateway's `SupervisorHost`
    /// service.
    pub async fn start(
        supervision: &SharedSupervision,
        gateway_endpoint: String,
        tls_ca_path: Option<&Path>,
    ) -> Result<Self> {
        let base_dir = supervisor_state_root();
        let sock_dir = base_dir.join("sock");
        let private_dir = base_dir.join("private");
        let instance_root = private_dir.join("instances");
        let socket_path = sock_dir.join("runtime.sock");

        ensure_dir_mode(&base_dir, 0o711)?;
        ensure_dir_mode(&sock_dir, 0o711)?;
        ensure_dir_mode(&private_dir, 0o700)?;
        ensure_dir_mode(&instance_root, 0o700)?;
        let _ = std::fs::remove_file(&socket_path);

        let exe = std::env::current_exe().map_err(|error| {
            Error::execution(format!(
                "resolve current executable for shared supervisor: {error}"
            ))
        })?;
        let resolved_tls_ca = tls_ca_path
            .map(Path::to_path_buf)
            .or_else(crate::bootstrap::local_tls_ca_path)
            .filter(|path| path.is_file());

        let (stop, stopped) = watch::channel(false);
        let token_rx = supervision.credentials();
        let initial_credential = token_rx.borrow().clone();

        let spec = ChildLaunchSpec {
            exe,
            gateway_endpoint,
            socket_path: socket_path.clone(),
            instance_root,
            tls_ca_path: resolved_tls_ca,
        };
        let (initial_child, initial_stdin) = spec
            .spawn(initial_credential.as_ref())
            .await
            .map_err(|error| {
                Error::execution(format!("spawn shared supervisor child process: {error}"))
            })?;
        let initial_pid = initial_child.id();

        tokio::spawn(supervise_child(
            spec,
            initial_child,
            initial_stdin,
            token_rx,
            stopped,
        ));
        wait_for_socket(&socket_path).await?;

        info!(
            pid = ?initial_pid,
            socket = %socket_path.display(),
            "Managed shared supervisor child process ready"
        );

        Ok(Self {
            socket_dir: sock_dir,
            socket_path,
            stop,
        })
    }

    /// Host directory containing the shared supervisor's Unix domain socket.
    ///
    /// Bind-mounting the directory (rather than the socket file directly) lets
    /// running containers reconnect if the supervisor child process respawns
    /// and binds a new socket inode.
    #[must_use]
    pub fn socket_dir(&self) -> &Path {
        &self.socket_dir
    }

    /// Host path of the Unix domain socket owned by this shared supervisor.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

async fn supervise_child(
    spec: ChildLaunchSpec,
    initial_child: Child,
    initial_stdin: ChildStdin,
    mut token_rx: watch::Receiver<Option<SupervisorCredential>>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut current = Some((initial_child, initial_stdin));
    loop {
        let (mut child, mut stdin) = if let Some(pair) = current.take() {
            pair
        } else {
            let latest = token_rx.borrow().clone();
            match spec.spawn(latest.as_ref()).await {
                Ok((child, stdin)) => {
                    info!(
                        pid = ?child.id(),
                        socket = %spec.socket_path.display(),
                        "Respawned shared supervisor child process"
                    );
                    (child, stdin)
                }
                Err(error) => {
                    warn!(%error, "Failed to respawn shared supervisor child process");
                    if wait_backoff(&mut stopped).await {
                        return;
                    }
                    continue;
                }
            }
        };

        // Keep the child's stdin pipe open for both rotating JWT delivery and
        // parent-liveness detection (closing stdin on shutdown or parent crash
        // triggers immediate child exit).
        let exited = loop {
            let next_credential = tokio::select! {
                () = wait_for_stop(&mut stopped) => break None,
                status = child.wait() => break Some(status),
                changed = token_rx.changed() => {
                    if changed.is_err() {
                        break None;
                    }
                    token_rx.borrow_and_update().clone()
                }
            };
            if let Some(credential) = next_credential
                && let Err(error) = write_token_update(&mut stdin, &credential).await
            {
                warn!(%error, "Failed to stream rotated token to shared supervisor");
            }
        };
        drop(stdin);

        let Some(status) = exited else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return;
        };

        if *stopped.borrow() {
            return;
        }
        match status {
            Ok(exit) => warn!(%exit, "Shared supervisor child process exited; respawning"),
            Err(error) => {
                warn!(%error, "Failed waiting on shared supervisor child process; respawning");
            }
        }
        if wait_backoff(&mut stopped).await {
            return;
        }
    }
}

async fn write_token_update(
    stdin: &mut ChildStdin,
    credential: &SupervisorCredential,
) -> std::io::Result<()> {
    let update = crate::supervisor::SharedSupervisorTokenUpdate {
        token: credential.token.expose_secret().to_string(),
    };
    write_json_line(stdin, &update).await
}

async fn write_json_line<T: serde::Serialize + Sync>(
    stdin: &mut ChildStdin,
    value: &T,
) -> std::io::Result<()> {
    let mut encoded = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    encoded.push(b'\n');
    stdin.write_all(&encoded).await?;
    stdin.flush().await
}

async fn wait_for_stop(stopped: &mut watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stop| *stop).await;
}

async fn wait_backoff(stopped: &mut watch::Receiver<bool>) -> bool {
    let stop_signaled = tokio::select! {
        () = wait_for_stop(stopped) => true,
        () = tokio::time::sleep(CHILD_RESTART_BACKOFF) => false,
    };
    stop_signaled || *stopped.borrow()
}

async fn wait_for_socket(socket_path: &Path) -> Result<()> {
    let deadline = tokio::time::Instant::now() + SOCKET_READY_TIMEOUT;
    loop {
        if socket_path.exists() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::execution(format!(
                "shared supervisor child did not bind {} within {:?}",
                socket_path.display(),
                SOCKET_READY_TIMEOUT
            )));
        }
        tokio::time::sleep(SOCKET_READY_POLL).await;
    }
}

/// Returns a short, user-owned runtime directory for the shared supervisor's
/// Unix domain sockets (`runtime.sock` and per-instance `ssh.sock`).
///
/// Using `XDG_RUNTIME_DIR` keeps socket paths well below the 108-byte Linux
/// `sockaddr_un.sun_path` limit even when `HOME` or `XDG_STATE_HOME` is long.
fn supervisor_state_root() -> PathBuf {
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(runtime_dir).join("openshell-sup");
    }
    let uid = rustix::process::getuid().as_raw();
    std::env::temp_dir().join(format!("openshell-sup-{uid}"))
}

fn ensure_dir_mode(path: &Path, mode: u32) -> Result<()> {
    std::fs::create_dir_all(path)
        .map_err(|error| Error::execution(format!("create {}: {error}", path.display())))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|error| Error::execution(format!("chmod {}: {error}", path.display())))?;
    Ok(())
}
