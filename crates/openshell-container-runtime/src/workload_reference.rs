// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Node-local process evidence for OCI workloads.

use std::io;
use std::path::Path;

use openshell_core::workload_reference::LocalProcessHandle;

/// Identify named volumes that need a backing check. Even a read-only host
/// mount can expose a control socket that accepts write requests.
pub fn retained_mount_volume<'a>(
    kind: Option<&str>,
    name: Option<&'a str>,
) -> io::Result<Option<&'a str>> {
    if matches!(kind, Some("tmpfs" | "image")) {
        return Ok(None);
    }
    if kind == Some("volume")
        && let Some(name) = name.filter(|name| !name.is_empty())
    {
        return Ok(Some(name));
    }
    Err(io::Error::other(
        "a retained workload has an unverified mount",
    ))
}

/// Engine whose native container ID is bound to the sandbox generation.
#[derive(Clone, Copy, Debug)]
pub enum Engine {
    /// Docker Engine with a directly connected dockerd socket.
    Docker,
    /// Podman's local API service.
    Podman,
}

impl Engine {
    /// Check that a trusted local engine answers the socket in the driver's PID namespace.
    /// A forwarding proxy has different credentials from the engine it contacts.
    #[cfg(target_os = "linux")]
    pub async fn is_local(self, socket: &Path) -> bool {
        // Limit the handshake even when the socket accepts but the API never answers.
        let Ok(Ok(responder)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), engine_responder(socket)).await
        else {
            return false;
        };
        if !trusted_engine_owner(responder.uid, rustix::process::geteuid()) {
            return false;
        }
        let pid = responder.pid.as_raw_pid();
        let (Ok(peer), Ok(own)) = (
            tokio::fs::read_to_string(format!("/proc/{pid}/status")).await,
            tokio::fs::read_to_string("/proc/self/status").await,
        ) else {
            return false;
        };
        let expected = match self {
            Self::Docker => "dockerd",
            Self::Podman => "podman",
        };
        // A Docker-group member can read status for the root-owned daemon, even
        // when ptrace restrictions hide exe and ns/pid. A single NStgid matching
        // SCM_CREDENTIALS places the responder in this procfs mount's PID view.
        peer.lines().any(|line| {
            line.strip_prefix("Name:")
                .is_some_and(|name| name.trim() == expected)
        }) && in_procfs_pid_namespace(&own, std::process::id())
            && u32::try_from(pid).is_ok_and(|pid| in_procfs_pid_namespace(&peer, pid))
    }

    /// Process references require a Linux engine and Linux procfs.
    #[cfg(not(target_os = "linux"))]
    pub fn is_local(self, _socket: &Path) -> std::future::Ready<bool> {
        std::future::ready(false)
    }

    /// Capture a live process and verify its membership in the engine's exact container cgroup.
    /// Callers also check its current engine PID and the generation before returning the reference.
    #[cfg(target_os = "linux")]
    pub async fn capture(self, container_id: &str, pid: u32) -> io::Result<LocalProcessHandle> {
        let scheme = match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
        };
        let handle = LocalProcessHandle::capture(format!("{scheme}://{container_id}"), pid)?;
        let groups = tokio::fs::read_to_string(format!("/proc/{pid}/cgroup")).await?;
        if !self.contains_init(&groups, container_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "workload PID is outside its container cgroup",
            ));
        }
        handle.ensure_live()?;
        Ok(handle)
    }

    /// Return an unsupported error outside Linux.
    #[cfg(not(target_os = "linux"))]
    pub fn capture(
        self,
        _container_id: &str,
        _pid: u32,
    ) -> std::future::Ready<io::Result<LocalProcessHandle>> {
        std::future::ready(Err(io::ErrorKind::Unsupported.into()))
    }

    #[cfg(any(test, target_os = "linux"))]
    fn contains_init(self, groups: &str, id: &str) -> bool {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let scope = match self {
            Self::Docker => format!("docker-{id}.scope"),
            Self::Podman => format!("libpod-{id}.scope"),
        };
        let podman_cgroup = format!("libpod-{id}");
        let podman_payload = format!("libpod-payload-{id}");
        groups
            .lines()
            .filter_map(|line| line.splitn(3, ':').nth(2))
            .any(|name| {
                let path = Path::new(name);
                let leaf = path.file_name().and_then(|component| component.to_str());
                if leaf == Some(scope.as_str())
                    || (leaf == Some("container")
                        && path
                            .parent()
                            .and_then(Path::file_name)
                            .is_some_and(|parent| parent == scope.as_str()))
                {
                    return true;
                }
                match self {
                    Self::Docker => leaf == Some(id),
                    // Podman's cgroupfs and split modes give the payload its own leaf.
                    Self::Podman => {
                        leaf == Some(podman_cgroup.as_str())
                            || leaf == Some(podman_payload.as_str())
                    }
                }
            })
    }
}

#[cfg(target_os = "linux")]
fn in_procfs_pid_namespace(status: &str, pid: u32) -> bool {
    status
        .lines()
        .find_map(|line| line.strip_prefix("NStgid:"))
        .and_then(|ids| ids.trim().parse::<u32>().ok())
        == Some(pid)
}

// A rootless engine owner controls its workload metadata. Only the driver service
// account and the host administrator may supply evidence for this broker.
#[cfg(target_os = "linux")]
fn trusted_engine_owner(engine: rustix::process::Uid, driver: rustix::process::Uid) -> bool {
    engine.is_root() || engine == driver
}

/// Read the kernel credentials attached to the engine's first response byte.
/// With socket activation the listener's `SO_PEERCRED` identifies systemd,
/// while `SCM_CREDENTIALS` identifies the process that handled the request.
#[cfg(target_os = "linux")]
async fn engine_responder(socket: &Path) -> io::Result<rustix::net::UCred> {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
    use std::io::IoSliceMut;
    use std::mem::MaybeUninit;
    use tokio::io::{AsyncWriteExt as _, Interest};
    let mut stream = tokio::net::UnixStream::connect(socket).await?;
    rustix::net::sockopt::set_socket_passcred(&stream, true)?;
    stream
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    stream
        .async_io(Interest::READABLE, || {
            let mut first = [0u8; 1];
            let mut ancillary = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmCredentials(1))];
            let mut control = RecvAncillaryBuffer::new(&mut ancillary);
            let received = recvmsg(
                &stream,
                &mut [IoSliceMut::new(&mut first)],
                &mut control,
                RecvFlags::DONTWAIT,
            )?;
            if received.bytes != 1 || first[0] != b'H' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "engine did not answer the HTTP ping",
                ));
            }
            control
                .drain()
                .find_map(|message| match message {
                    RecvAncillaryMessage::ScmCredentials(cred) => Some(cred),
                    _ => None,
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "engine response has no sender credentials",
                    )
                })
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::Engine;

    #[test]
    fn retained_mounts_require_verifiable_storage() {
        use super::retained_mount_volume;
        assert!(retained_mount_volume(Some("bind"), None).is_err());
        assert!(retained_mount_volume(None, None).is_err());
        assert_eq!(retained_mount_volume(Some("tmpfs"), None).unwrap(), None);
        assert_eq!(
            retained_mount_volume(Some("volume"), Some("data")).unwrap(),
            Some("data")
        );
        assert!(retained_mount_volume(Some("volume"), None).is_err());
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn socket_activation_identifies_the_process_writing_the_response() {
        use super::engine_responder;
        use std::os::fd::OwnedFd;
        use std::process::Stdio;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("engine.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            // The test owns the listening socket; the engine inherits a connected
            // socket and writes the response, as with socket activation.
            let stream = listener.accept().await.unwrap().0.into_std().unwrap();
            stream.set_nonblocking(false).unwrap();
            let input = OwnedFd::from(stream.try_clone().unwrap());
            let output = OwnedFd::from(stream);
            let mut child = tokio::process::Command::new("sh")
                .args([
                    "-c",
                    "IFS= read -r line; printf 'HTTP/1.1 200 OK\\r\\n\\r\\n'",
                ])
                .stdin(Stdio::from(input))
                .stdout(Stdio::from(output))
                .spawn()
                .unwrap();
            let pid = i32::try_from(child.id().unwrap()).unwrap();
            assert!(child.wait().await.unwrap().success());
            pid
        });
        let responder = engine_responder(&socket).await.unwrap();
        assert_eq!(responder.pid.as_raw_pid(), server.await.unwrap());
        assert_ne!(
            u32::try_from(responder.pid.as_raw_pid()).unwrap(),
            std::process::id()
        );
        assert_eq!(responder.uid, rustix::process::getuid());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn engine_owner_must_be_root_or_the_driver_account() {
        use rustix::process::Uid;
        let driver = Uid::from_raw(1000);
        assert!(super::trusted_engine_owner(driver, driver));
        assert!(super::trusted_engine_owner(Uid::ROOT, driver));
        assert!(!super::trusted_engine_owner(driver, Uid::ROOT));
        assert!(!super::trusted_engine_owner(Uid::from_raw(1001), driver));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nested_or_unobservable_engine_pid_namespaces_are_rejected() {
        assert!(super::in_procfs_pid_namespace("NStgid:\t123\n", 123));
        for status in ["NStgid:\t123\t1\n", "NStgid:\t13\n", "Pid:\t123\n"] {
            assert!(!super::in_procfs_pid_namespace(status, 123));
        }
    }

    #[test]
    fn only_an_exact_container_cgroup_identifies_the_init_process() {
        let id = "0123456789abcdef".repeat(4);
        assert!(
            Engine::Docker.contains_init(&format!("0::/system.slice/docker-{id}.scope\n"), &id)
        );
        assert!(Engine::Podman.contains_init(&format!("0::/user.slice/libpod-{id}.scope\n"), &id));
        assert!(Engine::Docker.contains_init(&format!("8:cpu,memory:/docker/{id}\n"), &id));
        assert!(Engine::Docker.contains_init(
            &format!("0::/system.slice/docker-{id}.scope/container\n"),
            &id
        ));
        assert!(!Engine::Docker.contains_init(
            &format!("0::/system.slice/docker-{id}.scope/nested/container\n"),
            &id
        ));
        for path in [
            format!("libpod-{id}.scope/container"),
            format!("libpod-{id}"),
            format!("libpod-payload-{id}"),
        ] {
            assert!(Engine::Podman.contains_init(&format!("0::/user.slice/{path}"), &id));
        }
        for path in [
            format!("libpod-{id}.scope/other/container"),
            format!("libpod-payload-{id}/child"),
            format!("libpod-{id}-extra"),
        ] {
            assert!(!Engine::Podman.contains_init(&format!("0::/user.slice/{path}"), &id));
        }
        assert!(!Engine::Docker.contains_init(&format!("0::/docker/{id}/child\n"), &id));
        assert!(!Engine::Docker.contains_init(&format!("0::/other/prefix-{id}\n"), &id));
        assert!(!Engine::Docker.contains_init("0::/docker/abc\n", "abc"));
    }
}
