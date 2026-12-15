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

/// Whether an option of the engine's `local` volume driver names the volume's storage.
///
/// With `type` and `device` the driver mounts what they name, such as an NFS
/// export or a block device, and needs no `bind` flag in `o` to do it. Such a
/// volume lives outside the engine's own volume directory.
#[must_use]
pub fn local_volume_option_names_storage(option: &str) -> bool {
    option.eq_ignore_ascii_case("type") || option.eq_ignore_ascii_case("device")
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
        let pid = responder.pid;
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
            && in_procfs_pid_namespace(&peer, pid)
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
async fn engine_responder(socket: &Path) -> io::Result<Responder> {
    use std::os::fd::AsFd as _;
    use tokio::io::{AsyncWriteExt as _, Interest};
    let mut stream = tokio::net::UnixStream::connect(socket).await?;
    rustix::net::sockopt::set_socket_passcred(&stream, true)?;
    stream
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    stream
        .async_io(Interest::READABLE, || receive_responder(stream.as_fd()))
        .await
}

/// Process that wrote the engine's response, as the kernel reported it.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Responder {
    pid: u32,
    uid: rustix::process::Uid,
}

/// Receive the first response byte with the sender credentials that the kernel
/// attached to it.
///
/// The credentials are read as plain integers. The kernel reports PID 0 for a
/// sender that this PID namespace cannot see, and a decoder that models a PID
/// as non-zero has no valid value for that report.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
// libc types the control length as `size_t` on glibc and as `socklen_t` on musl.
#[allow(clippy::useless_conversion)]
fn receive_responder(socket: std::os::fd::BorrowedFd<'_>) -> io::Result<Responder> {
    use nix::libc;
    use std::os::fd::AsRawFd as _;

    // `struct ucred` is three 32-bit fields on every Linux target.
    const UCRED_BYTES: u32 = 12;
    const _: () = assert!(size_of::<libc::ucred>() == UCRED_BYTES as usize);

    let invalid = |reason: &'static str| io::Error::new(io::ErrorKind::InvalidData, reason);
    let mut first = [0u8; 1];
    let mut data = libc::iovec {
        iov_base: first.as_mut_ptr().cast(),
        iov_len: first.len(),
    };
    // `u64` storage aligns the buffer for `cmsghdr`.
    let mut control = [0u64; 8];
    // SAFETY: `CMSG_SPACE` only does arithmetic on its argument.
    let space = usize::try_from(unsafe { libc::CMSG_SPACE(UCRED_BYTES) })
        .ok()
        .filter(|space| *space <= size_of_val(&control))
        .ok_or_else(|| invalid("unexpected control message layout"))?;
    // SAFETY: an all-zero `msghdr` is valid: null pointers and zero lengths.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut data;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // Room for the credentials alone, so the kernel discards a descriptor that
    // a peer attaches and does not install it in this process.
    message.msg_controllen = space.try_into().map_err(io::Error::other)?;
    let received = loop {
        // SAFETY: `message` points at `first` and `control`, which are live and
        // writable for the lengths set above. A failed call leaves `message`
        // as it was, so the next pass can use it again.
        let received =
            unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut message, libc::MSG_DONTWAIT) };
        if received >= 0 {
            break received;
        }
        let error = io::Error::last_os_error();
        // A signal that interrupts the call read nothing, so the call runs
        // again. A socket that is not ready yet reports `WouldBlock`, which
        // the caller's readiness loop retries.
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    if received != 1 || first[0] != b'H' {
        return Err(invalid("engine did not answer the HTTP ping"));
    }
    // SAFETY: `message` still describes `control`. A header that is not null
    // lies inside the control bytes that the kernel wrote there.
    let header = unsafe { libc::CMSG_FIRSTHDR(&raw const message) };
    if header.is_null() || message.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(invalid("engine response has no sender credentials"));
    }
    // SAFETY: `header` is not null and points at a `cmsghdr` inside `control`.
    let (level, kind) = unsafe { ((*header).cmsg_level, (*header).cmsg_type) };
    if level != libc::SOL_SOCKET || kind != libc::SCM_CREDENTIALS {
        return Err(invalid("engine response has no sender credentials"));
    }
    // SAFETY: `header` is the first header in `control`, whose initialized
    // storage holds at least a header and a `ucred`, so the read stays inside
    // it. `read_unaligned` assumes nothing about the payload's alignment, and
    // every bit pattern is a valid `ucred`.
    let credentials = unsafe {
        libc::CMSG_DATA(header)
            .cast::<libc::ucred>()
            .read_unaligned()
    };
    responder_from(credentials)
}

/// Refuse a responder that the kernel could not name in this PID namespace.
#[cfg(target_os = "linux")]
fn responder_from(credentials: nix::libc::ucred) -> io::Result<Responder> {
    let pid = u32::try_from(credentials.pid)
        .ok()
        .filter(|pid| *pid != 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "engine responder is outside this PID namespace",
            )
        })?;
    Ok(Responder {
        pid,
        uid: rustix::process::Uid::from_raw(credentials.uid),
    })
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
            let pid = child.id().unwrap();
            assert!(child.wait().await.unwrap().success());
            pid
        });
        let responder = engine_responder(&socket).await.unwrap();
        assert_eq!(responder.pid, server.await.unwrap());
        assert_ne!(responder.pid, std::process::id());
        assert_eq!(responder.uid, rustix::process::getuid());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_responder_outside_this_pid_namespace_is_refused() {
        use nix::libc::ucred;
        let named = |pid| {
            super::responder_from(ucred {
                pid,
                uid: 0,
                gid: 0,
            })
        };
        // The kernel reports PID 0 for a sender it cannot name here.
        assert!(named(0).is_err());
        assert!(named(-1).is_err());
        assert_eq!(named(42).unwrap().pid, 42);
    }

    #[test]
    fn local_volume_options_that_name_storage_are_recognized() {
        use super::local_volume_option_names_storage;
        for option in ["type", "device", "Device"] {
            assert!(local_volume_option_names_storage(option));
        }
        // The engine's own volumes carry at most mount flags.
        for option in ["o", "size", "devices"] {
            assert!(!local_volume_option_names_storage(option));
        }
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
