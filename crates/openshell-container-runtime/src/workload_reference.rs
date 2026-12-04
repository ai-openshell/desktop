// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Node-local process evidence for OCI workloads.

use std::io;
use std::path::Path;

use openshell_core::workload_reference::LocalProcessHandle;

/// Engine whose native container ID is bound to the sandbox generation.
#[derive(Clone, Copy, Debug)]
pub enum Engine {
    /// Docker Engine with a directly connected dockerd socket.
    Docker,
    /// Podman's local API service.
    Podman,
}

impl Engine {
    /// Check that the engine answering the socket is in the driver's PID namespace.
    /// A forwarding proxy has different credentials from the engine it contacts.
    #[cfg(target_os = "linux")]
    pub async fn is_local(self, socket: &Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        // Limit the handshake even when the socket accepts but the API never answers.
        let Ok(Ok(pid)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), engine_responder(socket)).await
        else {
            return false;
        };
        let daemon = std::path::PathBuf::from(format!("/proc/{pid}"));
        let Ok(exe) = std::fs::read_link(daemon.join("exe")) else {
            return false;
        };
        let (Ok(peer), Ok(own)) = (
            std::fs::metadata(daemon.join("ns/pid")),
            std::fs::metadata("/proc/self/ns/pid"),
        ) else {
            return false;
        };
        let expected = match self {
            Self::Docker => "dockerd",
            Self::Podman => "podman",
        };
        exe.file_name().is_some_and(|name| name == expected)
            && (peer.dev(), peer.ino()) == (own.dev(), own.ino())
    }

    /// Process references require a Linux engine and Linux procfs.
    #[cfg(not(target_os = "linux"))]
    #[allow(clippy::unused_async)] // The engine check connects asynchronously on Linux.
    pub async fn is_local(self, _socket: &Path) -> bool {
        false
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
    #[allow(clippy::unused_async)] // The Linux implementation reads procfs asynchronously.
    pub async fn capture(self, _container_id: &str, _pid: u32) -> io::Result<LocalProcessHandle> {
        Err(io::ErrorKind::Unsupported.into())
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
                if leaf == Some(scope.as_str()) {
                    return true;
                }
                match self {
                    Self::Docker => leaf == Some(id),
                    // crun puts the payload directly below its systemd scope.
                    // Podman's cgroupfs and split modes give the payload its own leaf.
                    Self::Podman => {
                        leaf == Some(podman_cgroup.as_str())
                            || leaf == Some(podman_payload.as_str())
                            || (leaf == Some("container")
                                && path
                                    .parent()
                                    .and_then(Path::file_name)
                                    .is_some_and(|parent| parent == scope.as_str()))
                    }
                }
            })
    }
}

/// Read the kernel credentials attached to the engine's first response byte.
/// With socket activation the listener's `SO_PEERCRED` identifies systemd,
/// while `SCM_CREDENTIALS` identifies the process that handled the request.
#[cfg(target_os = "linux")]
async fn engine_responder(socket: &Path) -> io::Result<i32> {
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
            if received.bytes != 1 || first != [b'H'] {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "engine did not answer the HTTP ping",
                ));
            }
            control
                .drain()
                .find_map(|message| match message {
                    RecvAncillaryMessage::ScmCredentials(cred) => Some(cred.pid.as_raw_pid()),
                    _ => None,
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "engine response has no sender PID",
                    )
                })
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::Engine;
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
        assert_eq!(responder, server.await.unwrap());
        assert_ne!(u32::try_from(responder).unwrap(), std::process::id());
    }

    #[test]
    fn only_an_exact_container_cgroup_identifies_the_init_process() {
        let id = "0123456789abcdef".repeat(4);
        assert!(
            Engine::Docker.contains_init(&format!("0::/system.slice/docker-{id}.scope\n"), &id)
        );
        assert!(Engine::Podman.contains_init(&format!("0::/user.slice/libpod-{id}.scope\n"), &id));
        assert!(Engine::Docker.contains_init(&format!("8:cpu,memory:/docker/{id}\n"), &id));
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
