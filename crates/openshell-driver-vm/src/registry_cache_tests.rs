// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use oci_client::client::ClientProtocol;
use oci_client::manifest::OCI_IMAGE_INDEX_MEDIA_TYPE;
use tokio::io::AsyncReadExt as _;

/// Stands in for the bytes read from the operator's `sandbox_runtime_path`.
const SANDBOX_BINARY: &[u8] = b"\x7fELFsandbox";

/// A loopback registry with independent HEAD identity and GET contents. Blob
/// requests without fixture contents fail before reaching a VM or formatter.
struct Registry {
    address: String,
    requests: Arc<std::sync::Mutex<Vec<String>>>,
    server: JoinHandle<()>,
}

impl Registry {
    async fn start(
        head_digest: String,
        objects: HashMap<String, Vec<u8>>,
        get_digest: Option<String>,
        mut retry_once: bool,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                openshell_core::net::set_tcp_nodelay_best_effort(&stream);
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                    assert!(request.len() < 16 * 1024);
                }
                let request = String::from_utf8(request).unwrap();
                let mut parts = request.split_whitespace();
                let method = parts.next().unwrap();
                let path = parts.next().unwrap();
                recorded.lock().unwrap().push(format!("{method} {path}"));
                let manifest = path.strip_prefix("/v2/test/image/manifests/");
                let mut digest = None;
                let (status, body) = if path == "/v2/" {
                    ("200 OK", b"{}".as_slice())
                } else if manifest.is_some() && method == "HEAD" {
                    digest = Some(head_digest.clone());
                    ("200 OK", b"".as_slice())
                } else if let Some(body) = manifest.and_then(|key| objects.get(key)) {
                    if retry_once {
                        retry_once = false;
                        ("503 Service Unavailable", b"retry".as_slice())
                    } else {
                        digest = Some(get_digest.clone().unwrap_or_else(|| sha256(body)));
                        ("200 OK", body.as_slice())
                    }
                } else if let Some(body) = path
                    .strip_prefix("/v2/test/image/blobs/")
                    .and_then(|key| objects.get(key))
                {
                    ("200 OK", body.as_slice())
                } else {
                    ("404 Not Found", b"fixture has no blob".as_slice())
                };
                let digest_header = digest.map_or_else(String::new, |value| {
                    format!("Docker-Content-Digest: {value}\r\n")
                });
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{digest_header}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                // The client may close the connection early, for example
                // when a body is over its limit.
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.write_all(body).await;
                let _ = stream.shutdown().await;
            }
        });
        Self {
            address,
            requests,
            server,
        }
    }

    async fn with_layers(layers: Vec<(&str, Vec<u8>)>) -> Self {
        let mut manifest: serde_json::Value = serde_json::from_slice(&manifest("config")).unwrap();
        let mut objects = HashMap::new();
        manifest["layers"] = layers
            .into_iter()
            .map(|(media_type, bytes)| {
                let digest = sha256(&bytes);
                let descriptor = serde_json::json!({
                    "mediaType": media_type, "digest": digest, "size": bytes.len()
                });
                objects.insert(digest, bytes);
                descriptor
            })
            .collect();
        let body = serde_json::to_vec(&manifest).unwrap();
        let digest = sha256(&body);
        objects.insert(digest.clone(), body.clone());
        objects.insert("latest".into(), body);
        Self::start(digest, objects, None, false).await
    }

    fn reference(&self, digest: Option<&str>) -> String {
        let suffix = digest.map_or_else(|| ":latest".to_string(), |value| format!("@{value}"));
        format!("{}/test/image{suffix}", self.address)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// The driver's client, built by [`registry_client_with`] as in production,
/// for the plain-HTTP loopback registries of these tests.
fn client() -> OciClient {
    registry_client_with(ClientConfig {
        protocol: ClientProtocol::Http,
        // An explicit proxy stops reqwest from using the proxy environment
        // variables, and `no_proxy` sends loopback requests around it, so the
        // registries are reached directly on any machine. (`*` would not do:
        // it matches host names, not addresses.)
        http_proxy: Some("http://127.0.0.1:9".to_string()),
        https_proxy: Some("http://127.0.0.1:9".to_string()),
        no_proxy: Some("127.0.0.0/8".to_string()),
        read_timeout: Some(Duration::from_secs(5)),
        connect_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .unwrap()
}

fn sha256(body: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(body))
}

fn manifest(label: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": OCI_IMAGE_MEDIA_TYPE,
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": sha256(label.as_bytes()),
            "size": label.len(),
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": sha256(label.as_bytes()),
            "size": label.len(),
        }],
    }))
    .unwrap()
}

fn index(body: &[u8]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": OCI_IMAGE_INDEX_MEDIA_TYPE,
        "manifests": [{
            "mediaType": OCI_IMAGE_MEDIA_TYPE,
            "digest": sha256(body),
            "size": body.len(),
            "platform": { "os": "linux", "architecture": linux_oci_arch() },
        }],
    }))
    .unwrap()
}

fn driver(root: &Path) -> VmDriver {
    let socket_root_fd = rustix::fs::open(
        root,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    VmDriver {
        kernel: None,
        config: VmDriverConfig {
            state_dir: root.to_path_buf(),
            ..Default::default()
        },
        socket_root: root.to_path_buf(),
        socket_root_fd: Arc::new(SocketRootFd {
            fd: socket_root_fd,
            cleanup_path: None,
        }),
        launcher_bin: root.join("unused-vm-launcher"),
        host_supervisor_command: None,
        registry: Arc::new(Mutex::new(HashMap::new())),
        image_cache_lock: Arc::new(Mutex::new(())),
        preparation_root: None,
        events: broadcast::channel(WATCH_BUFFER).0,
        gpu_inventory: None,
        lifecycle_extensions: Arc::new(LifecycleExtensionRegistry::new()),
    }
}

async fn ensure_image(
    driver: &VmDriver,
    image_ref: &str,
    client: &OciClient,
    bootstrap: bool,
) -> Result<String, Status> {
    if bootstrap {
        driver
            .ensure_cached_registry_rootfs_image(
                "test",
                image_ref,
                client,
                &RegistryAuth::Anonymous,
                SANDBOX_BINARY,
            )
            .await
    } else {
        driver
            .ensure_prepared_registry_image_disk(
                "test",
                image_ref,
                Path::new("unused"),
                client,
                &RegistryAuth::Anonymous,
            )
            .await
            .map(|prepared| prepared.image_identity)
    }
}

async fn rejects_unbound_manifest(bootstrap: bool) {
    // The GET body and its header agree with each other, but not with HEAD.
    // Before the fix this passed manifest verification and requested blobs.
    let trusted = manifest("trusted");
    let replacement = manifest("replacement");
    let trusted_digest = sha256(&trusted);
    let registry = Registry::start(
        trusted_digest.clone(),
        HashMap::from([
            ("latest".to_string(), replacement.clone()),
            (trusted_digest.clone(), replacement),
        ]),
        None,
        false,
    )
    .await;
    let root = tempfile::tempdir().unwrap();
    let driver = driver(root.path());
    let identity = if bootstrap {
        bootstrap_image_cache_identity(&trusted_digest, SANDBOX_BINARY)
    } else {
        prepared_image_cache_identity(&trusted_digest, &driver.config)
    };
    // An upgrade must not silently reuse an entry populated by older code.
    let legacy_identity = if bootstrap {
        format!(
            "sandbox-bootstrap-rootfs-ext4-v5:openshell-{}:guest-{}:{trusted_digest}",
            openshell_core::VERSION,
            sandbox_guest_runtime_identity(SANDBOX_BINARY),
        )
    } else {
        format!(
            "sandbox-prepared-rootfs-ext4-umoci-v3:openshell-{}:image-account:{trusted_digest}",
            openshell_core::VERSION,
        )
    };
    assert_ne!(legacy_identity, identity);
    let legacy_path = image_cache_rootfs_image(root.path(), &legacy_identity);
    fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    fs::write(&legacy_path, b"legacy unverified disk").unwrap();

    let client = client();
    let error = ensure_image(&driver, &registry.reference(None), &client, bootstrap)
        .await
        .unwrap_err();
    assert!(error.message().contains("Invalid digest"), "{error}");
    assert!(error.message().contains(&trusted_digest), "{error}");
    assert!(
        registry
            .requests()
            .iter()
            .all(|request| !request.contains("/blobs/"))
    );
    assert!(!image_cache_rootfs_image(root.path(), &identity).exists());

    // A subsequent consumer pins the trusted image. It must miss the cache,
    // fetch that manifest, and fail rather than receive the replacement disk.
    let error = ensure_image(
        &driver,
        &registry.reference(Some(&trusted_digest)),
        &client,
        bootstrap,
    )
    .await
    .unwrap_err();
    assert!(error.message().contains("Invalid digest"), "{error}");
    assert!(!image_cache_rootfs_image(root.path(), &identity).exists());
    assert_eq!(fs::read(legacy_path).unwrap(), b"legacy unverified disk");
}

#[tokio::test]
async fn prepared_registry_cache_rejects_manifest_identity_mismatch() {
    rejects_unbound_manifest(false).await;
}

#[tokio::test]
async fn bootstrap_registry_cache_rejects_manifest_identity_mismatch() {
    rejects_unbound_manifest(true).await;
}

async fn accepts_sha512_pin(bootstrap: bool) {
    let trusted = manifest("trusted");
    for is_index in [false, true] {
        let top = if is_index {
            index(&trusted)
        } else {
            trusted.clone()
        };
        let digest = format!("sha512:{:x}", sha2::Sha512::digest(&top));
        // Canonical SHA-256 response headers are valid for a SHA-512 request.
        // The complete pin must still be checked, including for an index.
        let registry = Registry::start(
            sha256(&top),
            HashMap::from([(digest.clone(), top), (sha256(&trusted), trusted.clone())]),
            None,
            false,
        )
        .await;
        let root = tempfile::tempdir().unwrap();
        let driver = driver(root.path());
        let error = ensure_image(
            &driver,
            &registry.reference(Some(&digest)),
            &client(),
            bootstrap,
        )
        .await
        .unwrap_err();
        // Reaching the deliberate blob 404 proves real cache staging and
        // manifest verification succeeded without requiring a VM or formatter.
        let expected = if bootstrap {
            "failed to download layer"
        } else {
            "failed to download config"
        };
        assert!(error.message().contains(expected), "{error}");
        assert!(error.message().contains("fixture has no blob"), "{error}");
        let requests = registry.requests();
        assert!(requests.contains(&format!("GET /v2/test/image/manifests/{digest}")));
        assert!(!requests.iter().any(|request| request.starts_with("HEAD ")));
        if is_index {
            assert!(requests.contains(&format!(
                "GET /v2/test/image/manifests/{}",
                sha256(&trusted)
            )));
        }
        assert!(requests.contains(&format!("GET /v2/test/image/blobs/{}", sha256(b"trusted"))));
    }
}

#[tokio::test]
async fn bootstrap_registry_cache_accepts_sha512_pins_and_canonical_sha256_headers() {
    accepts_sha512_pin(true).await;
}

#[tokio::test]
async fn prepared_registry_cache_accepts_sha512_pins_and_canonical_sha256_headers() {
    accepts_sha512_pin(false).await;
}

#[tokio::test]
async fn registry_pulls_pin_single_and_index_manifests_across_tag_changes_and_retries() {
    let trusted = manifest("trusted");
    let replacement = manifest("replacement");
    for is_index in [false, true] {
        for caller_pinned in [false, true] {
            let top = if is_index {
                index(&trusted)
            } else {
                trusted.clone()
            };
            let top_digest = sha256(&top);
            let registry = Registry::start(
                top_digest.clone(),
                HashMap::from([
                    ("latest".to_string(), replacement.clone()),
                    (top_digest.clone(), top),
                    (sha256(&trusted), trusted.clone()),
                ]),
                None,
                true,
            )
            .await;
            let client = client();
            let reference = parse_registry_reference(
                &registry.reference(caller_pinned.then_some(top_digest.as_str())),
            )
            .unwrap();
            let (reference, identity) =
                pin_registry_reference(&client, &reference, &RegistryAuth::Anonymous)
                    .await
                    .unwrap();
            let (pulled, platform_digest) =
                retry_registry_request_with_delay("test manifest", Duration::ZERO, || {
                    client.pull_image_manifest(&reference, &RegistryAuth::Anonymous)
                })
                .await
                .unwrap();
            assert_eq!(identity, top_digest);
            assert_eq!(platform_digest, sha256(&trusted));
            assert_eq!(pulled.config.digest, sha256(b"trusted"));
            let requests = registry.requests();
            assert!(
                !requests
                    .iter()
                    .any(|request| request == "GET /v2/test/image/manifests/latest")
            );
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| request.starts_with("HEAD "))
                    .count(),
                usize::from(!caller_pinned)
            );
            assert_eq!(
                requests
                    .iter()
                    .filter(
                        |request| *request == &format!("GET /v2/test/image/manifests/{top_digest}")
                    )
                    .count(),
                2
            );
        }
    }
}

#[tokio::test]
async fn registry_pulls_reject_changed_index_children_and_forged_get_headers() {
    let trusted = manifest("trusted");
    let replacement = manifest("replacement");
    for is_index in [false, true] {
        let top = if is_index {
            index(&trusted)
        } else {
            trusted.clone()
        };
        let digest = sha256(&top);
        let registry = Registry::start(
            digest.clone(),
            HashMap::from([
                (digest.clone(), top),
                (sha256(&trusted), replacement.clone()),
            ]),
            // Single manifest: even a forged GET header must not make the
            // replacement valid. Index: the child's own valid header differs.
            (!is_index).then(|| digest.clone()),
            false,
        )
        .await;
        let client = client();
        let reference = parse_registry_reference(&registry.reference(Some(&digest))).unwrap();
        let (reference, _) = pin_registry_reference(&client, &reference, &RegistryAuth::Anonymous)
            .await
            .unwrap();
        let error = client
            .pull_image_manifest(&reference, &RegistryAuth::Anonymous)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Invalid digest"), "{error}");
    }
}

#[tokio::test]
async fn registry_cache_preserves_caller_digest_when_head_uses_another_algorithm() {
    let trusted = manifest("trusted");
    let digest = sha256(&trusted);
    let registry = Registry::start(
        format!("sha512:{:x}", sha2::Sha512::digest(b"replacement")),
        HashMap::new(),
        None,
        false,
    )
    .await;
    let root = tempfile::tempdir().unwrap();
    let driver = driver(root.path());
    let client = client();
    for bootstrap in [false, true] {
        let identity = if bootstrap {
            bootstrap_image_cache_identity(&digest, SANDBOX_BINARY)
        } else {
            prepared_image_cache_identity(&digest, &driver.config)
        };
        let path = image_cache_rootfs_image(root.path(), &identity);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"verified cached disk").unwrap();
        assert_eq!(
            ensure_image(
                &driver,
                &registry.reference(Some(&digest)),
                &client,
                bootstrap
            )
            .await
            .unwrap(),
            identity,
        );
        assert_eq!(fs::read(path).unwrap(), b"verified cached disk");
    }
    assert!(
        registry
            .requests()
            .iter()
            .all(|request| request == "GET /v2/")
    );
}

#[tokio::test]
async fn bootstrap_registry_cache_hit_for_a_digest_pin_makes_no_registry_request() {
    let body = manifest("pinned");
    let digest = sha256(&body);
    let registry = Registry::start(
        digest.clone(),
        HashMap::from([("latest".to_string(), body.clone()), (digest.clone(), body)]),
        None,
        false,
    )
    .await;
    let root = tempfile::tempdir().unwrap();
    let driver = driver(root.path());
    let client = client();

    // Not cached yet: a digest pin still authenticates and fetches (and here
    // fails at the blobs the fixture does not serve).
    ensure_image(&driver, &registry.reference(Some(&digest)), &client, true)
        .await
        .unwrap_err();
    assert!(
        registry
            .requests()
            .iter()
            .any(|request| request.contains(&format!("/manifests/{digest}"))),
        "{:?}",
        registry.requests()
    );

    // Cached: the same pin boots from the cache with no request at all.
    let identity = bootstrap_image_cache_identity(&digest, SANDBOX_BINARY);
    let path = image_cache_rootfs_image(root.path(), &identity);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"cached disk").unwrap();
    let before = registry.requests().len();
    let resolved = ensure_image(&driver, &registry.reference(Some(&digest)), &client, true)
        .await
        .unwrap();
    assert_eq!(resolved, identity);
    assert_eq!(
        registry.requests().len(),
        before,
        "a digest-pinned cache hit reached the registry: {:?}",
        &registry.requests()[before..]
    );

    // A tag naming the same content still resolves through the registry.
    let resolved = ensure_image(&driver, &registry.reference(None), &client, true)
        .await
        .unwrap();
    assert_eq!(resolved, identity);
    assert!(
        registry.requests()[before..]
            .iter()
            .any(|request| request == "HEAD /v2/test/image/manifests/latest"),
        "{:?}",
        registry.requests()
    );
}

#[tokio::test]
async fn empty_bootstrap_layers_reuse_one_staging_directory() {
    let empty = tests::gzip_bytes(&[]);
    let mut layers = vec![("application/vnd.oci.image.layer.v1.tar+gzip", empty); 3];
    layers.push((
        "application/vnd.oci.image.layer.v1.tar",
        tests::tar_bytes_with_file("over-limit", b"x"),
    ));
    let registry = Registry::with_layers(layers).await;
    let image = registry.reference(None);
    let state = tempfile::tempdir().unwrap();
    let mut driver = driver(state.path());
    driver.config.bootstrap_extraction_max_bytes = std::num::NonZeroU64::new(1);
    let scratch = state.path().join("stage");
    let error = driver
        .pull_registry_image_rootfs(
            "test",
            &client(),
            &parse_registry_reference(&image).unwrap(),
            &RegistryAuth::Anonymous,
            &image,
            &scratch,
            &scratch.join("rootfs"),
        )
        .await
        .unwrap_err();
    assert!(error.message().contains("decoded layer tars"), "{error}");
    let staging_dirs = fs::read_dir(scratch.join("layers"))
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().unwrap().is_dir())
        .count();
    assert_eq!(staging_dirs, 1);
}

#[tokio::test]
async fn bootstrap_extraction_limit_spans_layers_and_cleans_failed_build() {
    let mut lower = tar::Builder::new(Vec::new());
    let mut dir = tar::Header::new_gnu();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_mode(0o555);
    dir.set_size(0);
    lower
        .append_data(&mut dir, "readonly", std::io::empty())
        .unwrap();
    tests::append_test_tar_file(&mut lower, "readonly/empty", b"");
    tests::append_test_tar_file(&mut lower, "shared", &[1; 4096]);
    let lower = lower.into_inner().unwrap();
    let upper = tests::tar_bytes_with_file("shared", &[2; 4096]);
    let registry = Registry::with_layers(vec![
        (
            "application/vnd.oci.image.layer.v1.tar+gzip",
            tests::gzip_bytes(&lower),
        ),
        (
            "application/vnd.oci.image.layer.v1.tar+zstd",
            zstd::encode_all(&upper[..], 0).unwrap(),
        ),
    ])
    .await;
    let image = registry.reference(None);
    let client = client();
    let state = tempfile::tempdir().unwrap();
    let mut driver = driver(state.path());
    let attempt = state.path().join("attempt");
    fs::create_dir(&attempt).unwrap();
    driver.preparation_root = Some(attempt.clone());
    // Four path components staged and three entries merged in the lower layer.
    // The upper file is charged again when staged and when merged.
    driver.config.bootstrap_extraction_max_bytes = std::num::NonZeroU64::new(9 * 4096 - 1);
    let error = ensure_image(&driver, &image, &client, true)
        .await
        .unwrap_err();
    assert!(
        error.message().contains("bootstrap extraction limit"),
        "{error}"
    );
    assert!(attempt.read_dir().unwrap().next().is_none());
    assert!(
        fs::read_dir(image_cache_root_dir(state.path()))
            .unwrap()
            .next()
            .is_none(),
        "a rejected image must not leave a cache entry"
    );

    driver.config.bootstrap_extraction_max_bytes = std::num::NonZeroU64::new(9 * 4096);
    let staging = state.path().join("retry");
    let rootfs = staging.join("rootfs");
    driver
        .pull_registry_image_rootfs(
            "test",
            &client,
            &parse_registry_reference(&image).unwrap(),
            &RegistryAuth::Anonymous,
            &image,
            &staging,
            &rootfs,
        )
        .await
        .unwrap();
    assert_eq!(fs::read(rootfs.join("shared")).unwrap(), [2; 4096]);
    assert!(!staging.join("layers").exists());
    assert_eq!(
        fs::metadata(rootfs.join("readonly"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o555
    );
    fs::set_permissions(rootfs.join("readonly"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn an_oversized_manifest_fails_once_without_a_retry() {
    let limit = usize::try_from(oci_transport::DEFAULT_MAX_METADATA_BYTES).unwrap();
    let oversized = vec![b' '; limit + 1];
    let registry = Registry::start(
        sha256(&oversized),
        HashMap::from([("latest".to_string(), oversized)]),
        None,
        false,
    )
    .await;
    let image = registry.reference(None);
    let state = tempfile::tempdir().unwrap();
    let scratch = state.path().join("stage");

    let error = driver(state.path())
        .pull_registry_image_rootfs(
            "test",
            &client(),
            &parse_registry_reference(&image).unwrap(),
            &RegistryAuth::Anonymous,
            &image,
            &scratch,
            &scratch.join("rootfs"),
        )
        .await
        .unwrap_err();

    assert!(error.message().contains("4194304 byte limit"), "{error}");
    let manifest_gets = registry
        .requests()
        .iter()
        .filter(|request| *request == "GET /v2/test/image/manifests/latest")
        .count();
    assert_eq!(manifest_gets, 1, "{:?}", registry.requests());
}

#[tokio::test]
async fn a_layer_larger_than_the_metadata_limit_is_downloaded() {
    let limit = usize::try_from(oci_transport::DEFAULT_MAX_METADATA_BYTES).unwrap();
    let contents = vec![7u8; limit + limit / 4];
    let registry = Registry::with_layers(vec![(
        "application/vnd.oci.image.layer.v1.tar",
        tests::tar_bytes_with_file("large", &contents),
    )])
    .await;
    let image = registry.reference(None);
    let state = tempfile::tempdir().unwrap();
    let staging = state.path().join("stage");
    let rootfs = staging.join("rootfs");

    driver(state.path())
        .pull_registry_image_rootfs(
            "test",
            &client(),
            &parse_registry_reference(&image).unwrap(),
            &RegistryAuth::Anonymous,
            &image,
            &staging,
            &rootfs,
        )
        .await
        .unwrap();

    assert_eq!(fs::read(rootfs.join("large")).unwrap(), contents);
}

#[tokio::test]
async fn a_blob_error_with_an_endless_body_keeps_its_status_and_is_retried() {
    // GATOR-7bb99f66-01: two 503 responses whose bodies do not end, then the
    // blob. Each error body is cut at its limit, the 503 is still reported,
    // and the pull is retried.
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt as _;

    // The server gives up on an error body after this many bytes, so that a
    // client that does not cut it fails the test instead of reading forever.
    const SERVED: usize = 64 * 1024 * 1024;
    // A client that cuts the body at 64 KiB closes the connection while the
    // server has written that much and what the socket buffers hold.
    const READ: usize = 16 * 1024 * 1024;

    let blob = b"layer bytes".to_vec();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let blob_requests = Arc::new(AtomicUsize::new(0));
    let most_served = Arc::new(AtomicUsize::new(0));
    let (requests, largest, body) = (blob_requests.clone(), most_served.clone(), blob.clone());
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (requests, largest, body) = (requests.clone(), largest.clone(), body.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let Ok(byte) = stream.read_u8().await else {
                        return;
                    };
                    head.push(byte);
                }
                if requests.fetch_add(1, Ordering::SeqCst) < 2 {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nTransfer-Encoding: chunked\r\n\
                              Connection: close\r\n\r\n",
                        )
                        .await;
                    let chunk = [b"4000\r\n".as_slice(), &[b'x'; 0x4000], b"\r\n"].concat();
                    let mut written = 0;
                    while written < SERVED && stream.write_all(&chunk).await.is_ok() {
                        written += chunk.len();
                    }
                    largest.fetch_max(written, Ordering::SeqCst);
                } else {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                }
            });
        }
    });
    let reference = parse_registry_reference(&format!("{address}/test/image:latest")).unwrap();
    let descriptor = OciDescriptor {
        media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
        digest: sha256(&blob),
        size: i64::try_from(blob.len()).unwrap(),
        ..Default::default()
    };
    let state = tempfile::tempdir().unwrap();
    let path = state.path().join("blob");

    let result = tokio::time::timeout(
        Duration::from_mins(1),
        pull_registry_blob_file("test", &client(), &reference, &descriptor, &path),
    )
    .await;
    server.abort();

    let largest = most_served.load(Ordering::SeqCst);
    assert!(
        largest < READ,
        "the client read {largest} bytes of an error body instead of cutting it"
    );
    assert!(result.expect("the pull did not finish").is_ok());
    assert_eq!(fs::read(&path).unwrap(), blob);
    assert_eq!(blob_requests.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_size_error_is_not_retried() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let error =
        || OciDistributionError::TransportError(Box::new(oci_transport::ResponseTooLarge::new(1)));
    assert!(!registry_error_is_retryable(&error()));
    let calls = AtomicUsize::new(0);

    let result: Result<(), _> = retry_registry_request("test", || {
        calls.fetch_add(1, Ordering::SeqCst);
        async { Err(error()) }
    })
    .await;

    assert!(oci_transport::response_too_large(&result.unwrap_err()).is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
