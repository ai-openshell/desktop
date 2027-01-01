// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Cap the registry responses that `oci-client` buffers in memory.
//!
//! STOPGAP. `oci-client` 0.19 reads manifests, image indexes, token responses
//! and error bodies into memory with no limit, and has no
//! `ClientConfig::max_response_bytes`. An upstream change that adds it exists
//! (github.com/elezar/rust-oci-client, commit e6ec1c9) but is not released.
//! Delete this module once a released `oci-client` has that option.
//! Tracked in ai-openshell/desktop#124.
//!
//! This module builds the same reqwest-based transport that `Client::new`
//! builds and wraps it, through `Client::new_with_transport`, in a transport
//! that fails a response with [`ResponseTooLarge`] once it declares or
//! delivers more than [`MAX_METADATA_BYTES`].
//!
//! # To remove this module
//!
//! `git revert` the commit that added it, or by hand:
//!
//! 1. Delete this file and `pub mod oci_response_limit;` in `lib.rs`.
//! 2. In `oci_binary::registry_client`, replace
//!    `oci_response_limit::build_client(config)` with `Client::new(config)` and
//!    set `max_response_bytes: oci_response_limit::MAX_METADATA_BYTES` in the
//!    `ClientConfig` (the field that replaces this module).
//! 3. In `oci_binary::classify`, replace `oci_response_limit::is_response_too_large(error)`
//!    with `matches!(error, OciDistributionError::ResponseTooLarge { .. })`.
//! 4. Remove the `http`, `http-body-util`, `reqwest` and `tower` dependencies
//!    from `crates/openshell-container-runtime/Cargo.toml`.
//! 5. Remove the sentence about the 4 MiB metadata cap from the fetching
//!    section of the Docker, Podman and VM driver READMEs (or keep it: it stays
//!    true with `max_response_bytes`).
//!
//! # What is not capped
//!
//! The body of a successful blob response is a layer. It streams into the
//! layer writer in `oci_binary`, which stops at the size the manifest
//! declares. A blob response that is not a success is an error body, which
//! `oci-client` buffers, so it is capped like any other.
//!
//! # Equivalence with the default client
//!
//! `oci-client` builds its default transport from `ClientConfig` in
//! `transport::configured_transport`, which it does not export. This module
//! repeats the parts that matter, so that the injected transport is not weaker:
//!
//! - HTTPS, certificate validation and the root store come from reqwest's
//!   rustls backend, which is the one `oci-client` enables by default.
//!   `accept_invalid_certificates` is honoured. No other TLS setting is read:
//!   the extra root certificate fields are empty for this crate's clients and
//!   `build_client` refuses a config that sets them (see below).
//! - Proxies come from the environment (reqwest's default) unless the config
//!   sets `https_proxy` or `http_proxy`, which `build_client` also refuses.
//! - Redirects follow reqwest's default policy, which strips credentials when
//!   the origin changes; requests marked `NoRedirect` (token requests) use a
//!   second client that never follows a redirect. Both match `oci-client`.
//! - `user_agent`, `connect_timeout` and `read_timeout` come from the config.
//!   `protocol` and `platform_resolver` are read by `oci-client` itself with
//!   an injected transport.

use http::header::CONTENT_LENGTH;
use http_body_util::{BodyExt, Limited};
use oci_client::client::{Client, ClientConfig};
use oci_client::errors::OciDistributionError;
use oci_client::transport::{
    Body, BoxError, EffectiveUrl, NoRedirect, Request, Response, Transport,
};
use tower::util::BoxCloneSyncService;
use tower::{Service, ServiceExt, service_fn};

/// The most bytes of one manifest, image index, token response or error body
/// that the client reads into memory. It is the limit Docker Distribution
/// applies to manifests.
pub const MAX_METADATA_BYTES: u64 = 4 * 1024 * 1024;

/// A registry response is larger than the metadata limit.
#[derive(Debug)]
pub struct ResponseTooLarge(pub u64);

impl std::fmt::Display for ResponseTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "registry response is larger than the {} byte limit",
            self.0
        )
    }
}

impl std::error::Error for ResponseTooLarge {}

/// Whether `error` is the registry response size error. It is final: a
/// registry that sends too much will do so again.
#[must_use]
pub fn is_response_too_large(error: &OciDistributionError) -> bool {
    match error {
        OciDistributionError::TransportError(source) => source.is::<ResponseTooLarge>(),
        _ => false,
    }
}

/// A registry client for `config` whose buffered responses are limited to
/// [`MAX_METADATA_BYTES`]. This is the one place `oci_binary` builds a client.
///
/// The config must not set the TLS root certificate or proxy fields; this
/// stopgap does not read them. If it cannot build its transport the client
/// fails every request, rather than falling back to an unlimited one.
#[must_use]
pub fn build_client(config: ClientConfig) -> Client {
    build_client_with_limit(config, MAX_METADATA_BYTES)
}

fn build_client_with_limit(config: ClientConfig, limit: u64) -> Client {
    let transport =
        unsupported(&config).map_or_else(|| bounded_transport(&config, limit), failing_transport);
    Client::new_with_transport(config, transport)
}

/// The reason this module cannot honour `config`, if it cannot.
fn unsupported(config: &ClientConfig) -> Option<String> {
    let unsupported = !config.tls_certs_only.is_empty()
        || !config.extra_root_certificates.is_empty()
        || config.https_proxy.is_some()
        || config.http_proxy.is_some()
        || config.no_proxy.is_some();
    unsupported.then(|| {
        "the response size limit does not support custom root certificates or proxies".to_string()
    })
}

/// A transport that fails every request with `message`.
fn failing_transport(message: String) -> Transport {
    BoxCloneSyncService::new(service_fn(move |_: Request| {
        let message = message.clone();
        async move { Err::<Response, BoxError>(message.into()) }
    }))
}

fn bounded_transport(config: &ClientConfig, limit: u64) -> Transport {
    match reqwest_transport(config) {
        Ok(inner) => limit_metadata(inner, limit),
        Err(error) => failing_transport(format!("cannot build the registry HTTP client: {error}")),
    }
}

/// `oci-client`'s default transport for native targets, built from the parts
/// of `config` that it reads.
fn reqwest_transport(config: &ClientConfig) -> Result<Transport, reqwest::Error> {
    let builder = || {
        let mut builder = reqwest::Client::builder()
            .user_agent(config.user_agent)
            .danger_accept_invalid_certs(config.accept_invalid_certificates);
        if let Some(timeout) = config.connect_timeout {
            builder = builder.connect_timeout(timeout);
        }
        if let Some(timeout) = config.read_timeout {
            builder = builder.read_timeout(timeout);
        }
        builder
    };
    let client = builder().build()?;
    let no_redirect = builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    Ok(BoxCloneSyncService::new(service_fn(
        move |request: Request| {
            let client = if request.extensions().get::<NoRedirect>().is_some() {
                no_redirect.clone()
            } else {
                client.clone()
            };
            async move {
                let request = reqwest::Request::try_from(request)?;
                let response = client.execute(request).await?;
                let effective_url = response.url().clone();
                let mut response = http::Response::from(response).map(Body::wrap);
                if let Ok(uri) = http::Uri::try_from(effective_url.as_str()) {
                    response.extensions_mut().insert(EffectiveUrl(uri));
                }
                Ok::<_, BoxError>(response)
            }
        },
    )))
}

/// Limit every response body except that of a successful blob request.
fn limit_metadata(inner: Transport, limit: u64) -> Transport {
    BoxCloneSyncService::new(service_fn(move |request: Request| {
        let blob = is_blob_request(&request);
        let mut inner = inner.clone();
        async move {
            let response = inner.ready().await?.call(request).await?;
            if blob && response.status().is_success() {
                return Ok::<Response, BoxError>(response);
            }
            // A declared length over the limit fails before any byte is read.
            let declared = response
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            if declared.is_some_and(|length| length > limit) {
                return Err(ResponseTooLarge(limit).into());
            }
            // Without a declared length the body is counted as it arrives.
            Ok(response.map(|body| {
                Body::wrap(
                    Limited::new(body, usize::try_from(limit).unwrap_or(usize::MAX))
                        .map_err(move |_| -> BoxError { ResponseTooLarge(limit).into() }),
                )
            }))
        }
    }))
}

/// A blob request is `/v2/<name>/blobs/<digest>`. The segment before the last
/// is checked, not a substring, so a repository called `blobs` cannot make a
/// manifest request look like one.
fn is_blob_request(request: &Request) -> bool {
    let mut segments = request.uri().path().rsplit('/');
    let _digest = segments.next();
    segments.next() == Some("blobs")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oci_binary::{FetchPolicy, fetch_sandbox_binary_with};
    use oci_client::Reference;
    use oci_client::client::ClientProtocol;
    use oci_client::manifest::OciDescriptor;
    use oci_client::secrets::RegistryAuth;
    use sha2::{Digest, Sha256};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const LIMIT: u64 = 1024;
    const LIMIT_BYTES: usize = 1024;
    const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";

    /// What the stub registry sends for one request.
    #[derive(Clone)]
    enum Reply {
        /// A complete response with `Content-Length`.
        Full {
            status: &'static str,
            headers: Vec<String>,
            body: Vec<u8>,
        },
        /// A `Content-Length` of `declared`, `sent` bytes, then silence.
        Declares { declared: u64, sent: usize },
        /// A chunked body with no length, as long as the client reads it.
        Endless,
    }

    fn full(status: &'static str, body: Vec<u8>) -> Reply {
        Reply::Full {
            status,
            headers: Vec::new(),
            body,
        }
    }

    /// A one-route-per-call stub registry on a loopback port. It records the
    /// request paths and, for an endless body, how many bytes it managed to send.
    struct Stub {
        port: u16,
        paths: Arc<Mutex<Vec<String>>>,
        endless_sent: Arc<Mutex<u64>>,
    }

    impl Stub {
        async fn start(route: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let paths = Arc::new(Mutex::new(Vec::new()));
            let endless_sent = Arc::new(Mutex::new(0));
            let route = Arc::new(route);
            let (recorded, sent) = (paths.clone(), endless_sent.clone());
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    let (route, recorded, sent) = (route.clone(), recorded.clone(), sent.clone());
                    tokio::spawn(async move {
                        serve(stream, &*route, &recorded, &sent).await;
                    });
                }
            });
            Self {
                port,
                paths,
                endless_sent,
            }
        }

        fn reference(&self) -> Reference {
            format!("127.0.0.1:{}/sandbox:test", self.port)
                .parse()
                .unwrap()
        }

        fn requests(&self, needle: &str) -> usize {
            let paths = self.paths.lock().unwrap();
            paths.iter().filter(|path| path.contains(needle)).count()
        }
    }

    async fn serve(
        mut stream: TcpStream,
        route: &(dyn Fn(&str) -> Reply + Send + Sync),
        paths: &Mutex<Vec<String>>,
        endless_sent: &Mutex<u64>,
    ) {
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        let text = String::from_utf8_lossy(&request);
        let path = text.split_whitespace().nth(1).unwrap_or("/").to_string();
        paths.lock().unwrap().push(path.clone());
        match route(&path) {
            Reply::Full {
                status,
                headers,
                body,
            } => {
                let head = format!(
                    "HTTP/1.1 {status}\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    headers.concat(),
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
            Reply::Declares { declared, sent } => {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {MANIFEST_TYPE}\r\n\
                     Content-Length: {declared}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&vec![b' '; sent]).await;
                // Hold the connection: a client that waits for the body hangs.
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            Reply::Endless => {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {MANIFEST_TYPE}\r\n\
                     Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let chunk = format!("4000\r\n{}\r\n", " ".repeat(0x4000));
                // Stop at 256 MiB so a missing limit ends the test.
                for _ in 0..16 * 1024 {
                    if stream.write_all(chunk.as_bytes()).await.is_err() {
                        return;
                    }
                    *endless_sent.lock().unwrap() += 0x4000;
                }
            }
        }
    }

    fn config() -> ClientConfig {
        ClientConfig {
            protocol: ClientProtocol::Http,
            ..Default::default()
        }
    }

    fn client() -> Client {
        build_client_with_limit(config(), LIMIT)
    }

    fn json(value: &serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(value).unwrap()
    }

    fn descriptor(blob: &[u8]) -> OciDescriptor {
        OciDescriptor {
            media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
            digest: format!("sha256:{:x}", Sha256::digest(blob)),
            size: i64::try_from(blob.len()).unwrap(),
            ..Default::default()
        }
    }

    /// A manifest request must fail within a second: a client that tried to
    /// read the whole body would wait for the 30 seconds the stub holds it.
    async fn manifest_error(client: &Client, stub: &Stub) -> OciDistributionError {
        tokio::time::timeout(
            Duration::from_secs(5),
            client.pull_manifest_raw(
                &stub.reference(),
                &RegistryAuth::Anonymous,
                &[MANIFEST_TYPE],
            ),
        )
        .await
        .expect("the client waited for the whole body")
        .expect_err("expected an error")
    }

    #[tokio::test]
    async fn a_manifest_that_declares_more_than_the_limit_fails_before_it_is_read() {
        let stub = Stub::start(|_| Reply::Declares {
            declared: 1 << 30,
            sent: 16,
        })
        .await;

        let error = manifest_error(&client(), &stub).await;

        assert!(is_response_too_large(&error), "{error}");
    }

    #[tokio::test]
    async fn a_body_with_no_declared_length_is_stopped_while_it_streams() {
        let stub = Stub::start(|_| Reply::Endless).await;

        let error = manifest_error(&client(), &stub).await;

        assert!(is_response_too_large(&error), "{error}");
        let sent = *stub.endless_sent.lock().unwrap();
        assert!(
            sent < 32 << 20,
            "the client let the registry send {sent} bytes"
        );
    }

    #[tokio::test]
    async fn an_oversized_token_response_is_rejected() {
        let stub = token_stub().await;

        let error = manifest_error(&client(), &stub).await;

        assert!(is_response_too_large(&error), "{error}");
        assert_eq!(stub.requests("/token"), 1);
    }

    /// A registry that demands a token and answers the token request with an
    /// oversized body.
    async fn token_stub() -> Stub {
        let port_cell = Arc::new(Mutex::new(0u16));
        let cell = port_cell.clone();
        let stub = Stub::start(move |path| {
            if path.starts_with("/token") {
                return full("200 OK", vec![b' '; 4 * LIMIT_BYTES]);
            }
            let port = *cell.lock().unwrap();
            Reply::Full {
                status: "401 Unauthorized",
                headers: vec![format!(
                    "WWW-Authenticate: Bearer realm=\"http://127.0.0.1:{port}/token\",service=\"s\"\r\n"
                )],
                body: Vec::new(),
            }
        })
        .await;
        *port_cell.lock().unwrap() = stub.port;
        stub
    }

    #[tokio::test]
    async fn the_error_body_of_a_failed_blob_request_is_capped() {
        let blob = b"layer".to_vec();
        let layer = descriptor(&blob);
        let stub = Stub::start(|path| {
            if path.contains("/blobs/") {
                return full("500 Internal Server Error", vec![b'x'; 4 * LIMIT_BYTES]);
            }
            full("200 OK", Vec::new())
        })
        .await;

        let mut sink = Vec::new();
        let error = client()
            .pull_blob(&stub.reference(), &layer, &mut sink)
            .await
            .expect_err("expected an error");

        assert!(is_response_too_large(&error), "{error}");
    }

    #[tokio::test]
    async fn a_manifest_within_the_limit_is_returned() {
        let manifest = json(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": "sha256:aa", "size": 2},
            "layers": [],
        }));
        assert!((manifest.len() as u64) < LIMIT);
        let body = manifest.clone();
        let stub = Stub::start(move |_| Reply::Full {
            status: "200 OK",
            headers: vec![format!("Content-Type: {MANIFEST_TYPE}\r\n")],
            body: body.clone(),
        })
        .await;

        let (bytes, _) = client()
            .pull_manifest_raw(
                &stub.reference(),
                &RegistryAuth::Anonymous,
                &[MANIFEST_TYPE],
            )
            .await
            .unwrap();

        assert_eq!(bytes.as_ref(), manifest.as_slice());
    }

    #[tokio::test]
    async fn a_large_successful_blob_is_not_limited() {
        let blob = vec![7u8; 64 * LIMIT_BYTES];
        let layer = descriptor(&blob);
        let body = blob.clone();
        let stub = Stub::start(move |_| full("200 OK", body.clone())).await;

        let mut sink = Vec::new();
        client()
            .pull_blob(&stub.reference(), &layer, &mut sink)
            .await
            .unwrap();

        assert_eq!(sink, blob);
    }

    #[test]
    fn a_blob_request_is_told_from_a_manifest_request_by_its_path_segments() {
        let request = |path: &str| {
            http::Request::get(format!("http://r.test{path}"))
                .body(Body::empty())
                .unwrap()
        };
        assert!(is_blob_request(&request("/v2/a/b/blobs/sha256:abc")));
        assert!(!is_blob_request(&request("/v2/a/manifests/latest")));
        // A repository named `blobs` is still a manifest request.
        assert!(!is_blob_request(&request("/v2/blobs/manifests/sha256:abc")));
        assert!(!is_blob_request(&request("/v2/blobs/tags/list")));
    }

    #[tokio::test]
    async fn an_oversized_response_is_not_retried() {
        let stub = Stub::start(|_| full("200 OK", vec![b' '; 4 * LIMIT_BYTES])).await;
        let cache = tempfile::tempdir().unwrap();
        let policy = FetchPolicy {
            attempts: 3,
            base_delay: Duration::from_millis(10),
            attempt_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(20),
        };

        let error = fetch_sandbox_binary_with(
            &client(),
            &stub.reference(),
            &RegistryAuth::Anonymous,
            cache.path(),
            "test",
            1 << 20,
            &policy,
        )
        .await
        .unwrap_err();

        assert!(error.contains("larger than"), "{error}");
        assert_eq!(stub.requests("/manifests/"), 1, "{error}");
    }

    #[tokio::test]
    async fn the_default_limit_is_four_mebibytes() {
        assert_eq!(MAX_METADATA_BYTES, 4 << 20);
        let stub = Stub::start(|_| full("200 OK", vec![b' '; (4 << 20) + 1])).await;

        let error = manifest_error(&build_client(config()), &stub).await;

        assert!(is_response_too_large(&error), "{error}");
    }

    // The checks below compare the injected transport with `oci-client`'s own.

    async fn send(transport: &mut Transport, request: Request) -> Result<Response, BoxError> {
        transport.ready().await?.call(request).await
    }

    fn get(url: &str, no_redirect: bool) -> Request {
        let mut request = http::Request::get(url).body(Body::empty()).unwrap();
        if no_redirect {
            request.extensions_mut().insert(NoRedirect);
        }
        request
    }

    #[tokio::test]
    async fn redirects_are_followed_except_for_token_requests() {
        let stub = Stub::start(|path| match path {
            "/start" => Reply::Full {
                status: "302 Found",
                headers: vec!["Location: /end\r\n".to_string()],
                body: Vec::new(),
            },
            _ => full("200 OK", b"done".to_vec()),
        })
        .await;
        let mut transport = reqwest_transport(&config()).unwrap();
        let url = format!("http://127.0.0.1:{}/start", stub.port);

        let followed = send(&mut transport, get(&url, false)).await.unwrap();
        let held = send(&mut transport, get(&url, true)).await.unwrap();

        assert_eq!(followed.status(), 200);
        assert_eq!(held.status(), 302);
        let effective = followed.extensions().get::<EffectiveUrl>().unwrap();
        assert_eq!(effective.0.path(), "/end");
    }

    #[tokio::test]
    async fn https_is_spoken_to_an_https_url_and_never_downgraded() {
        // A plain-HTTP server cannot complete a TLS handshake, so a request
        // that does not fail here would have gone out unencrypted.
        let stub = Stub::start(|_| full("200 OK", b"plain".to_vec())).await;
        let mut transport = reqwest_transport(&ClientConfig {
            connect_timeout: Some(Duration::from_secs(2)),
            read_timeout: Some(Duration::from_millis(500)),
            ..config()
        })
        .unwrap();

        let error = send(
            &mut transport,
            get(&format!("https://127.0.0.1:{}/", stub.port), false),
        )
        .await
        .unwrap_err();

        assert!(error.is::<reqwest::Error>(), "{error}");
    }

    #[tokio::test]
    async fn the_connect_and_read_timeouts_of_the_config_take_effect() {
        // Accepts connections and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                // Keep the connection open without answering.
                tokio::spawn(async move {
                    let _stream = stream;
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
            }
        });
        let client = build_client_with_limit(
            ClientConfig {
                read_timeout: Some(Duration::from_millis(200)),
                ..config()
            },
            LIMIT,
        );
        let reference: Reference = format!("127.0.0.1:{port}/sandbox:test").parse().unwrap();

        let error = tokio::time::timeout(
            Duration::from_secs(5),
            client.pull_manifest_raw(&reference, &RegistryAuth::Anonymous, &[MANIFEST_TYPE]),
        )
        .await
        .expect("the read timeout did not apply")
        .unwrap_err();

        assert!(
            matches!(&error, OciDistributionError::RequestError(error) if error.is_timeout()),
            "{error}"
        );
    }

    #[tokio::test]
    async fn the_platform_resolver_of_the_config_is_used() {
        let arm = json(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": "sha256:aa", "size": 2},
            "layers": [],
        }));
        let arm_digest = format!("sha256:{:x}", Sha256::digest(&arm));
        let index = json(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {"mediaType": MANIFEST_TYPE, "digest": "sha256:amd", "size": 1,
                 "platform": {"os": "linux", "architecture": "amd64"}},
                {"mediaType": MANIFEST_TYPE, "digest": arm_digest, "size": 1,
                 "platform": {"os": "linux", "architecture": "arm64"}},
            ],
        }));
        let route_digest = arm_digest.clone();
        let stub = Stub::start(move |path| {
            let (type_, body) = if path.ends_with(&route_digest) {
                (MANIFEST_TYPE, arm.clone())
            } else {
                ("application/vnd.oci.image.index.v1+json", index.clone())
            };
            Reply::Full {
                status: "200 OK",
                headers: vec![format!("Content-Type: {type_}\r\n")],
                body,
            }
        })
        .await;
        let client = build_client_with_limit(
            ClientConfig {
                platform_resolver: Some(Box::new(|manifests| {
                    manifests.iter().find_map(|entry| {
                        let platform = entry.platform.as_ref()?;
                        (platform.architecture.to_string() == "arm64").then(|| entry.digest.clone())
                    })
                })),
                ..config()
            },
            1 << 20,
        );

        client
            .pull_image_manifest(&stub.reference(), &RegistryAuth::Anonymous)
            .await
            .unwrap();

        assert_eq!(stub.requests(&arm_digest), 1);
        assert_eq!(stub.requests("sha256:amd"), 0);
    }

    #[tokio::test]
    async fn a_config_this_module_cannot_honour_fails_closed() {
        let stub = Stub::start(|_| full("200 OK", Vec::new())).await;
        let client = build_client_with_limit(
            ClientConfig {
                http_proxy: Some("http://127.0.0.1:1".to_string()),
                ..config()
            },
            LIMIT,
        );

        let error = manifest_error(&client, &stub).await;

        assert!(error.to_string().contains("does not support"), "{error}");
        assert_eq!(stub.requests("/"), 0);
    }
}
