// SPDX-License-Identifier: Apache-2.0

//! Per-sandbox control endpoint proxies owned by `openshelld`.
//!
//! Accepts inbound runtime connections on either a per-sandbox Unix socket
//! (Docker, Podman, libkrun) or a guest-CID-verified host `AF_VSOCK` port
//! (QEMU) and forwards each connection to the shared supervisor's routed
//! loopback TCP listener with the sandbox's opaque route preface.

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use openshell_container_runtime::shared_supervisor::{
    SharedControlEndpoint, SharedSupervisorError, validate_owned_dir,
};
use openshell_sandbox_backend::runtime_routed::encode_route_preface;
use tokio::io::AsyncWriteExt as _;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::warn;

use crate::shared_supervisor::{stopped_signal, wait_backoff};

/// Maximum concurrent forwarded control connections per sandbox endpoint.
/// Enough for one live control session plus overlapping reconnects/handshakes,
/// while preventing one sandbox endpoint from exhausting shared host resources.
const MAX_CONCURRENT_CONNECTIONS_PER_ENDPOINT: usize = 8;

/// Bound on establishing the loopback TCP connection to the shared supervisor
/// and writing the route preface.
const UPSTREAM_SETUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Running per-sandbox control proxy whose stop signal tears down both the
/// accept loop and every in-flight forwarded connection.
pub struct ControlProxy {
    stop: watch::Sender<bool>,
    cleanup_path: Option<PathBuf>,
}

impl ControlProxy {
    /// Stop the proxy and remove its Unix socket file if one was published.
    pub fn stop(self) {
        let _ = self.stop.send(true);
        if let Some(path) = self.cleanup_path {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Stop a superseded proxy whose Unix socket path has already been replaced
    /// atomically by a newer generation.
    pub fn stop_without_unlink(self) {
        let _ = self.stop.send(true);
    }
}

/// A bound control proxy ready to be published once placement succeeds.
pub struct StagedControlProxy {
    staging: Option<(PathBuf, PathBuf)>,
    proxy: ControlProxy,
}

impl StagedControlProxy {
    pub fn bind(
        endpoint: SharedControlEndpoint,
        runtime_address: watch::Receiver<Option<SocketAddr>>,
        route: String,
    ) -> Result<Self, SharedSupervisorError> {
        Self::bind_with_limits(
            endpoint,
            runtime_address,
            route,
            MAX_CONCURRENT_CONNECTIONS_PER_ENDPOINT,
            UPSTREAM_SETUP_TIMEOUT,
        )
    }

    fn bind_with_limits(
        endpoint: SharedControlEndpoint,
        runtime_address: watch::Receiver<Option<SocketAddr>>,
        route: String,
        max_connections: usize,
        setup_timeout: Duration,
    ) -> Result<Self, SharedSupervisorError> {
        let preface = encode_route_preface(&route)
            .map_err(|error| SharedSupervisorError::InvalidRegistration(error.to_string()))?;

        match endpoint {
            SharedControlEndpoint::Unix(target_path) => bind_unix(
                &target_path,
                runtime_address,
                preface,
                max_connections,
                setup_timeout,
            ),
            SharedControlEndpoint::Vsock { guest_cid, port } => bind_vsock(
                guest_cid,
                port,
                runtime_address,
                preface,
                max_connections,
                setup_timeout,
            ),
        }
    }

    pub fn commit(mut self) -> Result<ControlProxy, SharedSupervisorError> {
        if let Some((staging_path, target_path)) = self.staging.take() {
            if let Err(error) = std::fs::rename(&staging_path, &target_path) {
                let message = format!("install socket {}: {error}", target_path.display());
                self.proxy.stop_without_unlink();
                let _ = std::fs::remove_file(&staging_path);
                return Err(SharedSupervisorError::Internal(message));
            }
            self.proxy.cleanup_path = Some(target_path);
        }
        Ok(self.proxy)
    }

    pub fn discard(mut self) {
        self.proxy.stop_without_unlink();
        if let Some((staging_path, _)) = self.staging.take() {
            let _ = std::fs::remove_file(staging_path);
        }
    }
}

fn bind_unix(
    target_path: &Path,
    runtime_address: watch::Receiver<Option<SocketAddr>>,
    preface: Vec<u8>,
    max_connections: usize,
    setup_timeout: Duration,
) -> Result<StagedControlProxy, SharedSupervisorError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = target_path.parent().ok_or_else(|| {
        SharedSupervisorError::Internal(format!(
            "socket path has no parent directory: {}",
            target_path.display()
        ))
    })?;
    validate_owned_dir(parent).map_err(|error| {
        SharedSupervisorError::Internal(format!(
            "validate socket dir {}: {error}",
            parent.display()
        ))
    })?;
    // Keep the staging filename short (shorter than `control.sock`) so it
    // never exceeds the 108-byte `sun_path` limit when `target_path` fits.
    let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging_path = parent.join(format!(".{nonce:x}.s"));
    if let Ok(meta) = std::fs::symlink_metadata(&staging_path)
        && meta.file_type().is_symlink()
    {
        return Err(SharedSupervisorError::Internal(format!(
            "refusing to replace symlinked staging socket {}",
            staging_path.display()
        )));
    }
    let _ = std::fs::remove_file(&staging_path);

    let listener = tokio::net::UnixListener::bind(&staging_path).map_err(|error| {
        SharedSupervisorError::Unavailable(format!("bind {}: {error}", staging_path.display()))
    })?;
    // The sandbox runtime may run as any UID. The route and the sandbox's
    // pinned TLS identity, not the socket mode, authenticate the connection.
    if let Err(error) =
        std::fs::set_permissions(&staging_path, std::fs::Permissions::from_mode(0o666))
    {
        drop(listener);
        let _ = std::fs::remove_file(&staging_path);
        return Err(SharedSupervisorError::Internal(format!(
            "chmod {}: {error}",
            staging_path.display()
        )));
    }

    let (stop, stopped) = watch::channel(false);
    tokio::spawn(run_proxy(
        ProxyListener::Unix(listener),
        runtime_address,
        preface,
        max_connections,
        setup_timeout,
        stopped,
    ));
    Ok(StagedControlProxy {
        staging: Some((staging_path, target_path.to_path_buf())),
        proxy: ControlProxy {
            stop,
            cleanup_path: None,
        },
    })
}

fn bind_vsock(
    guest_cid: u32,
    port: u32,
    runtime_address: watch::Receiver<Option<SocketAddr>>,
    preface: Vec<u8>,
    max_connections: usize,
    setup_timeout: Duration,
) -> Result<StagedControlProxy, SharedSupervisorError> {
    let socket = socket2::Socket::new(socket2::Domain::VSOCK, socket2::Type::STREAM, None)
        .map_err(|error| {
            SharedSupervisorError::Unavailable(format!("create vsock socket: {error}"))
        })?;
    socket
        .set_nonblocking(true)
        .and_then(|()| socket.bind(&socket2::SockAddr::vsock(libc::VMADDR_CID_ANY, port)))
        .and_then(|()| socket.listen(64))
        .map_err(|error| {
            SharedSupervisorError::Unavailable(format!("bind vsock port {port}: {error}"))
        })?;
    // SAFETY: `socket` owns a valid descriptor and is moved into `AsyncFd`.
    // The descriptor is never closed or replaced while registered.
    #[allow(unsafe_code)]
    let listener = unsafe { AsyncFd::register(socket) }.map_err(|error| {
        SharedSupervisorError::Unavailable(format!("register vsock listener {port}: {error}"))
    })?;

    let (stop, stopped) = watch::channel(false);
    tokio::spawn(run_proxy(
        ProxyListener::Vsock {
            listener,
            guest_cid,
        },
        runtime_address,
        preface,
        max_connections,
        setup_timeout,
        stopped,
    ));
    Ok(StagedControlProxy {
        staging: None,
        proxy: ControlProxy {
            stop,
            cleanup_path: None,
        },
    })
}

enum ProxyListener {
    Unix(tokio::net::UnixListener),
    Vsock {
        listener: AsyncFd<socket2::Socket>,
        guest_cid: u32,
    },
}

impl ProxyListener {
    async fn accept(&self) -> std::io::Result<tokio::net::UnixStream> {
        match self {
            Self::Unix(listener) => Ok(listener.accept().await?.0),
            Self::Vsock {
                listener,
                guest_cid,
            } => loop {
                let mut ready = listener.readable().await?;
                match ready.try_io(|fd| fd.get_ref().accept()) {
                    Ok(Ok((socket, address))) => {
                        if address.as_vsock_address().map(|(cid, _)| cid) != Some(*guest_cid) {
                            continue;
                        }
                        socket.set_nonblocking(true)?;
                        let std_stream = std::os::unix::net::UnixStream::from(socket);
                        return tokio::net::UnixStream::from_std(std_stream);
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(_) => {}
                }
            },
        }
    }
}

async fn run_proxy(
    listener: ProxyListener,
    runtime_address: watch::Receiver<Option<SocketAddr>>,
    preface: Vec<u8>,
    max_connections: usize,
    setup_timeout: Duration,
    mut stopped: watch::Receiver<bool>,
) {
    let mut connections = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            () = stopped_signal(&mut stopped) => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => continue,
            result = listener.accept(), if connections.len() < max_connections => result,
        };
        let mut inbound = match accepted {
            Ok(stream) => stream,
            Err(error) => {
                warn!(%error, "shared supervisor control accept failed");
                if wait_backoff(&mut stopped, Duration::from_millis(100)).await {
                    break;
                }
                continue;
            }
        };
        let Some(target) = *runtime_address.borrow() else {
            warn!("shared supervisor runtime address is not ready; dropping connection");
            continue;
        };
        let preface = preface.clone();
        connections.spawn(async move {
            let result = async {
                let mut outbound = tokio::time::timeout(setup_timeout, async {
                    let mut stream =
                        openshell_core::net::connect_tcp_nodelay_best_effort(target).await?;
                    stream.write_all(&preface).await?;
                    Ok::<_, std::io::Error>(stream)
                })
                .await
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "shared supervisor control connection setup timed out",
                    )
                })??;
                tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await
            }
            .await;
            if let Err(error) = result {
                tracing::debug!(%error, "shared supervisor control connection ended");
            }
        });
    }
    connections.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use openshell_sandbox_backend::runtime_routed::new_route_handle;
    use tokio::io::AsyncReadExt as _;

    #[tokio::test]
    async fn socket_proxy_prepends_route_preface_and_tears_down_active_connections() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("control.sock");
        let route = new_route_handle();
        let expected_preface = encode_route_preface(&route).unwrap();

        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let (_addr_tx, addr_rx) = watch::channel(Some(upstream_addr));

        let proxy = StagedControlProxy::bind(
            SharedControlEndpoint::Unix(socket_path.clone()),
            addr_rx,
            route,
        )
        .unwrap()
        .commit()
        .unwrap();

        let mut client = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (mut server, _) = upstream.accept().await.unwrap();

        client.write_all(b"hello").await.unwrap();
        let mut received = vec![0_u8; expected_preface.len() + 5];
        server.read_exact(&mut received).await.unwrap();
        assert_eq!(
            &received[..expected_preface.len()],
            expected_preface.as_slice()
        );
        assert_eq!(&received[expected_preface.len()..], b"hello");

        // Stopping the proxy must tear down the active forwarded connection
        // and remove the published socket file.
        proxy.stop();
        assert!(!socket_path.exists());
        let mut buf = [0_u8; 8];
        let n = tokio::time::timeout(Duration::from_secs(2), server.read(&mut buf))
            .await
            .expect("active forwarded connection should close promptly on stop")
            .unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn discarding_staged_proxy_preserves_existing_live_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("control.sock");
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_addr_tx, addr_rx) = watch::channel(Some(upstream.local_addr().unwrap()));

        let route_a = new_route_handle();
        let preface_a = encode_route_preface(&route_a).unwrap();
        let live = StagedControlProxy::bind(
            SharedControlEndpoint::Unix(socket_path.clone()),
            addr_rx.clone(),
            route_a,
        )
        .unwrap()
        .commit()
        .unwrap();

        // Simulate a failed placement for a new generation: stage then discard.
        let failed = StagedControlProxy::bind(
            SharedControlEndpoint::Unix(socket_path.clone()),
            addr_rx,
            new_route_handle(),
        )
        .unwrap();
        failed.discard();

        // The original socket must still exist and forward traffic under route_a.
        let mut client = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (mut server, _) = upstream.accept().await.unwrap();
        client.write_all(b"still-alive").await.unwrap();
        let mut received = vec![0_u8; preface_a.len() + 11];
        server.read_exact(&mut received).await.unwrap();
        assert_eq!(&received[..preface_a.len()], preface_a.as_slice());
        assert_eq!(&received[preface_a.len()..], b"still-alive");

        live.stop();
    }

    #[tokio::test]
    async fn proxy_bounds_forwards_per_endpoint_without_disrupting_other_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let socket_a = dir.path().join("a.sock");
        let socket_b = dir.path().join("b.sock");
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_addr_tx, addr_rx) = watch::channel(Some(upstream.local_addr().unwrap()));

        let route_a = new_route_handle();
        let preface_a = encode_route_preface(&route_a).unwrap();
        let route_b = new_route_handle();
        let preface_b = encode_route_preface(&route_b).unwrap();

        let budget = 2;
        let proxy_a = StagedControlProxy::bind_with_limits(
            SharedControlEndpoint::Unix(socket_a.clone()),
            addr_rx.clone(),
            route_a,
            budget,
            UPSTREAM_SETUP_TIMEOUT,
        )
        .unwrap()
        .commit()
        .unwrap();
        let proxy_b = StagedControlProxy::bind_with_limits(
            SharedControlEndpoint::Unix(socket_b.clone()),
            addr_rx,
            route_b,
            budget,
            UPSTREAM_SETUP_TIMEOUT,
        )
        .unwrap()
        .commit()
        .unwrap();

        // Fill endpoint A's forwarding budget with held connections.
        let mut held_clients = Vec::new();
        let mut held_servers = Vec::new();
        for _ in 0..budget {
            let client = tokio::net::UnixStream::connect(&socket_a).await.unwrap();
            let (mut server, _) = upstream.accept().await.unwrap();
            let mut got_preface = vec![0_u8; preface_a.len()];
            server.read_exact(&mut got_preface).await.unwrap();
            assert_eq!(got_preface, preface_a);
            held_clients.push(client);
            held_servers.push(server);
        }

        // Extra synthetic connections to endpoint A must not allocate another
        // upstream forward while the budget is full.
        let _extra_client = tokio::net::UnixStream::connect(&socket_a).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(150), upstream.accept())
                .await
                .is_err(),
            "in-flight forwards for endpoint A must stay within its budget"
        );

        // Endpoint B must still forward immediately while A is saturated.
        let mut client_b = tokio::net::UnixStream::connect(&socket_b).await.unwrap();
        let (mut server_b, _) = tokio::time::timeout(Duration::from_secs(2), upstream.accept())
            .await
            .expect("endpoint B must not be blocked by endpoint A")
            .unwrap();
        client_b.write_all(b"ok").await.unwrap();
        let mut received_b = vec![0_u8; preface_b.len() + 2];
        server_b.read_exact(&mut received_b).await.unwrap();
        assert_eq!(&received_b[..preface_b.len()], preface_b.as_slice());
        assert_eq!(&received_b[preface_b.len()..], b"ok");

        // Releasing one held connection on A frees a slot for the queued one.
        drop(held_clients.pop());
        drop(held_servers.pop());
        let (mut server_a_extra, _) =
            tokio::time::timeout(Duration::from_secs(2), upstream.accept())
                .await
                .expect("releasing a held connection should admit the next forward")
                .unwrap();
        let mut got_preface = vec![0_u8; preface_a.len()];
        server_a_extra.read_exact(&mut got_preface).await.unwrap();
        assert_eq!(got_preface, preface_a);

        proxy_a.stop();
        proxy_b.stop();
    }
}
