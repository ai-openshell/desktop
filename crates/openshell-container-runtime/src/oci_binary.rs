// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Fetch a file from the single layer of an OCI image without a container
//! runtime.
//!
//! The sandbox image has one layer holding only the `openshell-sandbox`
//! binary; the guest kernel image has one layer holding the kernel next to
//! other build outputs. The functions resolve the manifest for the host's Linux
//! platform, download that layer, verify its digest, extract the file the
//! caller selects, let the caller validate it, and cache it by layer digest.

use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use crate::oci_response_limit;
use oci_client::Reference;
use oci_client::client::{Client, ClientConfig};
use oci_client::errors::OciDistributionError;
use oci_client::manifest::{ImageIndexEntry, OciDescriptor};
use oci_client::secrets::RegistryAuth;
use openshell_core::driver_utils::{
    extract_first_tar_entry, read_regular_file_bounded, supervisor_cache_path_with_base,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWrite;

/// Upper bound for the compressed layer and for the decompressed archive.
pub const DEFAULT_MAX_SANDBOX_BYTES: u64 = 256 * 1024 * 1024;

/// Upper bound for a guest kernel image layer and its decompressed archive.
/// The layer also holds the uncompressed `vmlinux` and the build config, so
/// this is well above the size of the kernel itself.
pub const DEFAULT_MAX_KERNEL_BYTES: u64 = 128 * 1024 * 1024;

/// Time allowed to open a connection to the registry.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Time allowed between two reads from the registry before the transfer stalls.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Timeouts and retries for the manifest and layer requests.
#[derive(Debug, Clone)]
pub struct FetchPolicy {
    /// Attempts per request, the first included.
    pub attempts: u32,
    /// Delay before the second attempt; it doubles for each further one.
    pub base_delay: Duration,
    /// Upper bound for one attempt.
    pub attempt_timeout: Duration,
    /// Upper bound for the whole fetch, retries and delays included.
    pub total_timeout: Duration,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        Self {
            attempts: 3,
            base_delay: Duration::from_millis(500),
            attempt_timeout: Duration::from_secs(180),
            total_timeout: Duration::from_secs(600),
        }
    }
}

/// A registry client that selects the Linux manifest for `architecture`
/// (`amd64` or `arm64`) when the reference is an image index.
///
/// The client has connect and read timeouts, which `oci-client` does not set by default, and
/// limits the size of the metadata responses it buffers.
#[must_use]
pub fn registry_client(architecture: &'static str) -> Client {
    oci_response_limit::build_client(ClientConfig {
        connect_timeout: Some(CONNECT_TIMEOUT),
        read_timeout: Some(READ_TIMEOUT),
        platform_resolver: Some(Box::new(move |manifests| {
            linux_platform_resolver(manifests, architecture)
        })),
        ..Default::default()
    })
}

/// The OCI architecture name of the host.
#[must_use]
pub fn host_oci_architecture() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn linux_platform_resolver(manifests: &[ImageIndexEntry], architecture: &str) -> Option<String> {
    manifests.iter().find_map(|entry| {
        let platform = entry.platform.as_ref()?;
        (platform.os.to_string() == "linux" && platform.architecture.to_string() == architecture)
            .then(|| entry.digest.clone())
    })
}

/// Which file of the layer's archive to take.
#[derive(Clone, Copy, Debug)]
pub enum Entry<'a> {
    /// The first entry, for an image whose layer holds one file.
    First,
    /// The regular file with this path in the archive (a leading `./` is
    /// ignored), for a layer that holds several files.
    Named(&'a str),
}

/// What to take out of an image layer and how to check it.
pub struct FileSpec<'a> {
    /// What the image is, for error messages ("sandbox image").
    pub what: &'a str,
    /// The file to take from the layer.
    pub entry: Entry<'a>,
    /// Limit for the compressed layer and for the decompressed archive.
    pub max_bytes: u64,
    /// Unix mode of the cached file.
    pub mode: u32,
    /// Where to cache the file, given the layer digest. The digest has been
    /// checked to be `sha256:` and 64 lowercase hex digits, so it is safe in a
    /// path.
    pub cache_path: &'a (dyn Fn(&str) -> PathBuf + Sync),
    /// Checks the file's content. It runs before the file is cached and again
    /// whenever a cached file is reused.
    pub validate: &'a (dyn Fn(&[u8]) -> Result<(), String> + Sync),
}

/// A file fetched from an image layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedFile {
    /// The cached file.
    pub path: PathBuf,
    /// Digest of the layer the file came from (`sha256:<hex>`).
    pub layer_digest: String,
    /// Lowercase hex SHA-256 of the file's content.
    pub sha256: String,
}

fn validate_elf(bytes: &[u8]) -> Result<(), String> {
    if bytes.starts_with(b"\x7fELF") {
        Ok(())
    } else {
        Err("layer does not contain a Linux ELF executable".to_string())
    }
}

/// Download, verify and cache the sandbox binary from `reference`.
///
/// The binary is stored under `cache_base` keyed by its layer digest, so a
/// repeated call for the same image reuses the cached file. Returns its path.
///
/// # Errors
///
/// Fails when the manifest does not have exactly one layer, the layer digest is
/// malformed, the layer exceeds `max_bytes`, its digest does not match, the
/// archive holds no file, the file is not a Linux ELF executable, or the
/// registry stays unavailable. Requests use [`FetchPolicy::default`].
pub async fn fetch_sandbox_binary(
    client: &Client,
    reference: &Reference,
    auth: &RegistryAuth,
    cache_base: &Path,
    driver_subdir: &str,
    max_bytes: u64,
) -> Result<PathBuf, String> {
    fetch_sandbox_binary_with(
        client,
        reference,
        auth,
        cache_base,
        driver_subdir,
        max_bytes,
        &FetchPolicy::default(),
    )
    .await
}

/// [`fetch_sandbox_binary`] with explicit timeouts and retries.
///
/// # Errors
///
/// As [`fetch_sandbox_binary`]; it also fails when `policy.total_timeout` passes.
pub async fn fetch_sandbox_binary_with(
    client: &Client,
    reference: &Reference,
    auth: &RegistryAuth,
    cache_base: &Path,
    driver_subdir: &str,
    max_bytes: u64,
    policy: &FetchPolicy,
) -> Result<PathBuf, String> {
    let cache_path =
        |digest: &str| supervisor_cache_path_with_base(cache_base, driver_subdir, digest);
    let fetched = fetch_layer_file_with(
        client,
        reference,
        auth,
        &FileSpec {
            what: "sandbox image",
            entry: Entry::First,
            max_bytes,
            mode: 0o755,
            cache_path: &cache_path,
            validate: &validate_elf,
        },
        policy,
    )
    .await?;
    Ok(fetched.path)
}

/// Download, verify and cache the file `spec` selects from the one layer of
/// the image at `reference`.
///
/// The file is stored where `spec.cache_path` says, keyed by layer digest, so
/// a repeated call for the same image reuses a cached file that still passes
/// `spec.validate`. Requests use [`FetchPolicy::default`].
///
/// # Errors
///
/// Fails when the manifest does not have exactly one layer, the layer digest is
/// malformed, the layer exceeds `spec.max_bytes`, its digest does not match, the
/// archive lacks the file, the file fails validation, or the registry stays
/// unavailable.
pub async fn fetch_layer_file(
    client: &Client,
    reference: &Reference,
    auth: &RegistryAuth,
    spec: &FileSpec<'_>,
) -> Result<FetchedFile, String> {
    fetch_layer_file_with(client, reference, auth, spec, &FetchPolicy::default()).await
}

/// [`fetch_layer_file`] with explicit timeouts and retries.
///
/// # Errors
///
/// As [`fetch_layer_file`]; it also fails when `policy.total_timeout` passes.
pub async fn fetch_layer_file_with(
    client: &Client,
    reference: &Reference,
    auth: &RegistryAuth,
    spec: &FileSpec<'_>,
    policy: &FetchPolicy,
) -> Result<FetchedFile, String> {
    tokio::time::timeout(
        policy.total_timeout,
        fetch_inner(client, reference, auth, spec, policy),
    )
    .await
    .unwrap_or_else(|_| {
        Err(format!(
            "fetching {} '{reference}' timed out after {:?}",
            spec.what, policy.total_timeout
        ))
    })
}

async fn fetch_inner(
    client: &Client,
    reference: &Reference,
    auth: &RegistryAuth,
    spec: &FileSpec<'_>,
    policy: &FetchPolicy,
) -> Result<FetchedFile, String> {
    let what = spec.what;
    let max_bytes = spec.max_bytes;
    let manifest_what = format!("fetch manifest for '{reference}'");
    let (manifest, _) = retrying(policy, &manifest_what, || async {
        client
            .pull_image_manifest(reference, auth)
            .await
            .map_err(|error| classify(&error))
    })
    .await?;
    let [layer] = manifest.layers.as_slice() else {
        return Err(format!(
            "{what} '{reference}' must have exactly one layer, found {}",
            manifest.layers.len()
        ));
    };
    if layer.size < 0 || layer.size.unsigned_abs() > max_bytes {
        return Err(format!(
            "{what} '{reference}' layer is {} bytes, over the {max_bytes} byte limit",
            layer.size
        ));
    }

    // The digest names a cache file, so it must be well formed before any path
    // is built from it.
    validate_layer_digest(&layer.digest)?;

    let cached = (spec.cache_path)(&layer.digest);
    let fetched = |bytes: &[u8]| FetchedFile {
        path: cached.clone(),
        layer_digest: layer.digest.clone(),
        sha256: format!("{:x}", Sha256::digest(bytes)),
    };
    // A cached file is reused only when it still matches the hash recorded
    // when it was written and still passes the caller's check, so a truncated
    // or altered file is fetched again. Both reads are bounded and refuse
    // anything but a regular file, so a damaged cache (an oversized file, a
    // FIFO) is a miss and cannot exhaust memory or stall startup.
    let sidecar = hash_sidecar(&cached);
    let cache_hit = tokio::task::spawn_blocking({
        let (cached, sidecar) = (cached.clone(), sidecar.clone());
        move || read_cached(&cached, &sidecar, max_bytes)
    })
    .await
    .ok()
    .flatten();
    if let Some(bytes) = cache_hit
        && (spec.validate)(&bytes).is_ok()
    {
        return Ok(fetched(&bytes));
    }

    // A registry that declares a size and streams more must not fill memory.
    let cap = layer.size.unsigned_abs();
    let blob_what = format!("download layer of '{reference}'");
    let blob = retrying(policy, &blob_what, || async {
        let mut writer = CappedWriter::new(cap);
        client
            .pull_blob(reference, layer, &mut writer)
            .await
            .map(|()| writer.into_inner())
            .map_err(|error| classify(&error))
    })
    .await?;
    let archive = decompress_layer(layer, &blob, max_bytes)?;
    let bytes = match spec.entry {
        Entry::First => extract_sole_tar_entry(&archive)?,
        Entry::Named(name) => extract_named_tar_entry(&archive, name)?,
    };
    (spec.validate)(&bytes)?;

    // The file lands first and its hash second, so a crash in between only
    // costs a second download.
    write_atomic(&cached, &bytes, spec.mode)?;
    write_atomic(&sidecar, fetched(&bytes).sha256.as_bytes(), 0o644)?;
    Ok(fetched(&bytes))
}

/// Longest recorded hash accepted: 64 hex digits and a newline, with room.
const MAX_SIDECAR_BYTES: u64 = 128;

/// The cached file if it is a regular file within `max_bytes` whose content
/// matches the hash recorded next to it, else `None`.
fn read_cached(cached: &Path, sidecar: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let bytes = read_regular_file_bounded(cached, max_bytes).ok()?;
    let recorded = read_regular_file_bounded(sidecar, MAX_SIDECAR_BYTES).ok()?;
    let recorded = std::str::from_utf8(&recorded).ok()?;
    (recorded.trim() == format!("{:x}", Sha256::digest(&bytes))).then_some(bytes)
}

/// Where the content hash of a cached file is recorded.
fn hash_sidecar(cached: &Path) -> PathBuf {
    let mut name = cached.as_os_str().to_os_string();
    name.push(".sha256");
    PathBuf::from(name)
}

enum Failure {
    Retry(String),
    Fatal(String),
}

/// Retryable: 408, 425, 429, 5xx (also from the token service), connect errors, timeouts and
/// transfers that break mid-body (including after an HTTP 200).
/// Everything else (401, 404, digest mismatch, size cap) is final.
fn classify(error: &OciDistributionError) -> Failure {
    let retry = match error {
        OciDistributionError::ServerError { code, .. }
        | OciDistributionError::RegistryError { code, .. } => status_is_retryable(*code),
        OciDistributionError::AuthenticationFailure { status, .. } => status_is_retryable(*status),
        OciDistributionError::RequestError(error) => {
            error.is_connect()
                || error.is_timeout()
                // The registry answered, then closed or reset the connection before
                // the whole body arrived.
                || error.is_body()
                || error
                    .status()
                    .is_some_and(|status| status.is_server_error() || status.as_u16() == 429)
        }
        // A registry that sends too much will do so again.
        error if oci_response_limit::is_response_too_large(error) => false,
        OciDistributionError::IoError(error) => !error
            .get_ref()
            .is_some_and(<dyn std::error::Error + Send + Sync>::is::<SizeCapExceeded>),
        _ => false,
    };
    if retry {
        Failure::Retry(error.to_string())
    } else if is_unauthorized(error) {
        Failure::Fatal(format!(
            "{error} (the registry rejected the request; for a private registry set \
             OPENSHELL_REGISTRY_TOKEN, optionally OPENSHELL_REGISTRY_USERNAME, and list \
             the registry host in OPENSHELL_REGISTRY_HOSTS, or no credentials are sent)"
        ))
    } else {
        Failure::Fatal(error.to_string())
    }
}

/// A status that is worth another attempt: request timeout, too early, too many
/// requests and any 5xx.
fn status_is_retryable(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500..=599)
}

fn is_unauthorized(error: &OciDistributionError) -> bool {
    match error {
        OciDistributionError::UnauthorizedError { .. }
        | OciDistributionError::AuthenticationFailure { .. } => true,
        OciDistributionError::ServerError { code, .. } => *code == 401,
        _ => false,
    }
}

/// Run `operation` up to `policy.attempts` times with exponential backoff, each
/// attempt under `policy.attempt_timeout`.
async fn retrying<T, Fut>(
    policy: &FetchPolicy,
    what: &str,
    mut operation: impl FnMut() -> Fut,
) -> Result<T, String>
where
    Fut: Future<Output = Result<T, Failure>>,
{
    let attempts = policy.attempts.max(1);
    let mut last = String::new();
    for attempt in 1..=attempts {
        match tokio::time::timeout(policy.attempt_timeout, operation()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(Failure::Fatal(message))) => return Err(format!("failed to {what}: {message}")),
            Ok(Err(Failure::Retry(message))) => last = message,
            Err(_) => last = format!("timed out after {:?}", policy.attempt_timeout),
        }
        if attempt < attempts {
            tokio::time::sleep(policy.base_delay * 2u32.pow(attempt - 1)).await;
        }
    }
    Err(format!(
        "failed to {what} after {attempts} attempts: {last}"
    ))
}

/// The error a [`CappedWriter`] returns once the cap is passed.
#[derive(Debug)]
struct SizeCapExceeded(u64);

impl std::fmt::Display for SizeCapExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "layer is larger than the {} byte limit", self.0)
    }
}

impl std::error::Error for SizeCapExceeded {}

/// An in-memory sink that fails once more than `cap` bytes are written.
struct CappedWriter {
    buffer: Vec<u8>,
    cap: u64,
}

impl CappedWriter {
    fn new(cap: u64) -> Self {
        Self {
            buffer: Vec::new(),
            cap,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.buffer
    }
}

impl AsyncWrite for CappedWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let total = self.buffer.len() as u64 + data.len() as u64;
        if total > self.cap {
            return Poll::Ready(Err(std::io::Error::other(SizeCapExceeded(self.cap))));
        }
        self.buffer.extend_from_slice(data);
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Require `sha256:` followed by 64 lowercase hex digits, so the digest cannot
/// escape the cache directory.
fn validate_layer_digest(digest: &str) -> Result<(), String> {
    let valid = digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if valid {
        Ok(())
    } else {
        Err(format!(
            "layer digest '{digest}' is not sha256: followed by 64 lowercase hex digits"
        ))
    }
}

/// Registry credentials for pulling from `registry`.
///
/// `OPENSHELL_REGISTRY_TOKEN` (with `OPENSHELL_REGISTRY_USERNAME`, default
/// `__token__`) is sent only when `registry` is listed in
/// `OPENSHELL_REGISTRY_HOSTS`. Otherwise the pull is anonymous, so a token
/// meant for one registry never reaches the registry an image happens to name.
#[must_use]
pub fn registry_auth_for(registry: &str) -> RegistryAuth {
    registry_auth_from(registry, |name| std::env::var(name).ok())
}

fn registry_auth_from(registry: &str, lookup: impl Fn(&str) -> Option<String>) -> RegistryAuth {
    let non_empty = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
    let Some(token) = non_empty("OPENSHELL_REGISTRY_TOKEN") else {
        return RegistryAuth::Anonymous;
    };
    let listed = non_empty("OPENSHELL_REGISTRY_HOSTS").is_some_and(|hosts| {
        hosts
            .split(',')
            .map(str::trim)
            .any(|host| !host.is_empty() && host.eq_ignore_ascii_case(registry))
    });
    if !listed {
        return RegistryAuth::Anonymous;
    }
    RegistryAuth::Basic(
        non_empty("OPENSHELL_REGISTRY_USERNAME").unwrap_or_else(|| "__token__".to_string()),
        token,
    )
}

/// Parse `sandbox_runtime_image` into a registry reference, without any
/// registry I/O. Detection and the fetch both use it, so they accept the same
/// values.
///
/// # Errors
///
/// Returns an error naming `sandbox_runtime_image` when the value is blank or
/// is not a valid image reference.
pub fn parse_sandbox_image(image: &str) -> Result<Reference, String> {
    if image.trim().is_empty() {
        return Err(
            "sandbox_runtime_image is empty: set it to an OCI image reference, \
                    or set sandbox_runtime_path"
                .to_string(),
        );
    }
    image
        .parse()
        .map_err(|error| format!("invalid sandbox_runtime_image '{image}': {error}"))
}

/// Resolve the sandbox binary a driver should use.
///
/// An explicit `path` always wins and is returned unchanged; `cache_base` is
/// not even called, so a driver with a path needs no cache directory. Otherwise
/// the binary is fetched from `image` into the cache under `cache_base()`. With
/// neither, the operator has configured no source and the error says so.
///
/// # Errors
///
/// Fails when neither source is set, the image reference is invalid, the cache
/// base cannot be resolved, or the fetch fails.
pub async fn resolve_sandbox_bin(
    path: Option<&Path>,
    image: Option<&str>,
    cache_base: impl FnOnce() -> Result<PathBuf, String>,
    driver_subdir: &str,
) -> Result<PathBuf, String> {
    if let Some(path) = path {
        return Ok(path.to_path_buf());
    }
    let Some(image) = image else {
        return Err(
            "sandbox_runtime_path is required unless sandbox_runtime_image is set: \
             set sandbox_runtime_path to a host file, or sandbox_runtime_image to an OCI image \
             holding the static openshell-sandbox binary"
                .to_string(),
        );
    };
    let reference = parse_sandbox_image(image)?;
    let cache_base = cache_base()?;
    fetch_sandbox_binary(
        &registry_client(host_oci_architecture()),
        &reference,
        &registry_auth_for(reference.registry()),
        &cache_base,
        driver_subdir,
        DEFAULT_MAX_SANDBOX_BYTES,
    )
    .await
}

/// Verify `blob` against the descriptor and return the decompressed archive.
fn decompress_layer(layer: &OciDescriptor, blob: &[u8], max_bytes: u64) -> Result<Vec<u8>, String> {
    verify_sha256(&layer.digest, blob)?;
    let mut archive = Vec::new();
    let limit = max_bytes.saturating_add(1);
    let media_type = layer.media_type.as_str();
    if media_type.contains("gzip") {
        flate2::read::GzDecoder::new(blob)
            .take(limit)
            .read_to_end(&mut archive)
    } else if media_type.contains("zstd") {
        zstd::stream::read::Decoder::new(blob)
            .map_err(|error| format!("open zstd layer: {error}"))?
            .take(limit)
            .read_to_end(&mut archive)
    } else if media_type.ends_with("tar") {
        blob.take(limit).read_to_end(&mut archive)
    } else {
        return Err(format!("unsupported layer media type '{media_type}'"));
    }
    .map_err(|error| format!("decompress layer: {error}"))?;
    if archive.len() as u64 > max_bytes {
        return Err(format!("layer expands past the {max_bytes} byte limit"));
    }
    Ok(archive)
}

/// The content of the regular file `name` in a tar archive.
fn extract_named_tar_entry(archive: &[u8], name: &str) -> Result<Vec<u8>, String> {
    let mut tar = tar::Archive::new(archive);
    let entries = tar
        .entries()
        .map_err(|error| format!("read tar archive: {error}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| format!("read tar entry: {error}"))?;
        let path = entry
            .path()
            .map_err(|error| format!("read tar entry path: {error}"))?;
        let path = path.to_string_lossy();
        if path.strip_prefix("./").unwrap_or(&path) != name {
            continue;
        }
        if !entry.header().entry_type().is_file() {
            return Err(format!("'{name}' in the layer is not a regular file"));
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|error| format!("read '{name}' from the layer: {error}"))?;
        if bytes.is_empty() {
            return Err(format!("'{name}' in the layer is empty"));
        }
        return Ok(bytes);
    }
    Err(format!("the layer does not contain '{name}'"))
}

/// Atomically write `bytes` to `path` through a sibling temp file, creating
/// parent directories and setting `mode` on Unix.
fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write as _;

    let dir = path
        .parent()
        .ok_or_else(|| format!("cache path '{}' has no parent", path.display()))?;
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("failed to create cache dir '{}': {error}", dir.display()))?;
    let mut temp = tempfile::Builder::new()
        .prefix(".openshell-fetch-")
        .tempfile_in(dir)
        .map_err(|error| format!("failed to create temp file in '{}': {error}", dir.display()))?;
    temp.write_all(bytes)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|error| format!("failed to write '{}': {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(mode))
            .map_err(|error| format!("failed to set mode on '{}': {error}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    temp.persist(path)
        .map_err(|error| format!("failed to persist '{}': {}", path.display(), error.error))?;
    Ok(())
}

/// The content of the one file in an archive that must hold only that file.
/// The shared extractor would silently ignore anything after the first entry.
fn extract_sole_tar_entry(archive: &[u8]) -> Result<Vec<u8>, String> {
    if has_more_than_one_entry(archive)? {
        return Err("layer must hold exactly one file but has more than one entry".to_string());
    }
    extract_first_tar_entry(archive)
}

fn has_more_than_one_entry(archive: &[u8]) -> Result<bool, String> {
    let read_error = |error: std::io::Error| format!("read layer archive: {error}");
    let mut archive = tar::Archive::new(archive);
    let mut count = 0;
    for entry in archive.entries().map_err(read_error)? {
        entry.map_err(read_error)?;
        count += 1;
        if count > 1 {
            return Ok(true);
        }
    }
    Ok(false)
}

fn verify_sha256(expected: &str, bytes: &[u8]) -> Result<(), String> {
    let Some(expected_hex) = expected.strip_prefix("sha256:") else {
        return Err(format!("unsupported layer digest '{expected}'"));
    };
    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual.eq_ignore_ascii_case(expected_hex) {
        Ok(())
    } else {
        Err(format!(
            "layer digest mismatch: expected {expected}, got sha256:{actual}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const ELF: &[u8] = b"\x7fELFsandbox";

    /// The decoded archive's first file, as the sandbox image is read.
    fn decode_first(layer: &OciDescriptor, blob: &[u8], max_bytes: u64) -> Result<Vec<u8>, String> {
        let archive = decompress_layer(layer, blob, max_bytes)?;
        let bytes = extract_sole_tar_entry(&archive)?;
        validate_elf(&bytes)?;
        Ok(bytes)
    }

    fn tar_of(name: &str, bytes: &[u8]) -> Vec<u8> {
        tar_of_many(&[(name, bytes)])
    }

    fn tar_of_many(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut archive = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut archive);
            for (name, bytes) in files {
                let mut header = tar::Header::new_gnu();
                header.set_path(name).unwrap();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append(&header, *bytes).unwrap();
            }
            builder.finish().unwrap();
        }
        archive
    }

    #[test]
    fn the_named_file_is_chosen_from_a_multi_file_layer() {
        let archive = tar_of_many(&[
            ("vmlinux", b"the uncompressed kernel"),
            ("./Image", b"the boot image"),
            ("vmlinux.config", b"CONFIG_X=y"),
        ]);
        assert_eq!(
            extract_named_tar_entry(&archive, "Image").unwrap(),
            b"the boot image"
        );
        assert_eq!(
            extract_named_tar_entry(&archive, "vmlinux").unwrap(),
            b"the uncompressed kernel"
        );
        let error = extract_named_tar_entry(&archive, "bzImage").unwrap_err();
        assert!(error.contains("bzImage"), "{error}");
        // A name must match whole: a suffix or prefix of another file is not it.
        assert!(extract_named_tar_entry(&archive, "config").is_err());
        assert!(extract_named_tar_entry(&archive, "vmlinux.conf").is_err());
    }

    #[test]
    fn a_named_file_that_is_empty_or_not_a_regular_file_is_rejected() {
        let archive = tar_of_many(&[("Image", b"")]);
        assert!(extract_named_tar_entry(&archive, "Image").is_err());

        let mut archive = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut archive);
            let mut header = tar::Header::new_gnu();
            header.set_path("Image").unwrap();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_cksum();
            builder.append(&header, std::io::empty()).unwrap();
            builder.finish().unwrap();
        }
        let error = extract_named_tar_entry(&archive, "Image").unwrap_err();
        assert!(error.contains("regular file"), "{error}");
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn descriptor(media_type: &str, blob: &[u8]) -> OciDescriptor {
        OciDescriptor {
            media_type: media_type.to_string(),
            digest: format!("sha256:{:x}", Sha256::digest(blob)),
            size: i64::try_from(blob.len()).unwrap(),
            ..Default::default()
        }
    }

    #[test]
    fn a_gzip_layer_yields_its_single_file() {
        let blob = gzip(&tar_of("openshell-sandbox", ELF));
        let layer = descriptor("application/vnd.oci.image.layer.v1.tar+gzip", &blob);
        assert_eq!(decode_first(&layer, &blob, 1 << 20).unwrap(), ELF);
    }

    #[test]
    fn zstd_and_plain_tar_layers_are_supported() {
        let archive = tar_of("openshell-sandbox", ELF);
        let zst = zstd::encode_all(archive.as_slice(), 1).unwrap();
        let layer = descriptor("application/vnd.oci.image.layer.v1.tar+zstd", &zst);
        assert_eq!(decode_first(&layer, &zst, 1 << 20).unwrap(), ELF);
        let layer = descriptor("application/vnd.oci.image.layer.v1.tar", &archive);
        assert_eq!(decode_first(&layer, &archive, 1 << 20).unwrap(), ELF);
    }

    #[test]
    fn a_digest_mismatch_is_rejected() {
        let blob = gzip(&tar_of("openshell-sandbox", ELF));
        let mut layer = descriptor("application/vnd.oci.image.layer.v1.tar+gzip", &blob);
        layer.digest = format!("sha256:{}", "0".repeat(64));
        let error = decode_first(&layer, &blob, 1 << 20).unwrap_err();
        assert!(error.contains("digest mismatch"), "{error}");
    }

    #[test]
    fn a_non_elf_file_is_rejected() {
        let blob = gzip(&tar_of("openshell-sandbox", b"#!/bin/sh\n"));
        let layer = descriptor("application/vnd.oci.image.layer.v1.tar+gzip", &blob);
        let error = decode_first(&layer, &blob, 1 << 20).unwrap_err();
        assert!(error.contains("ELF"), "{error}");
    }

    #[test]
    fn an_archive_that_expands_past_the_limit_is_rejected() {
        let blob = gzip(&tar_of("openshell-sandbox", &vec![b'x'; 64 * 1024]));
        let layer = descriptor("application/vnd.oci.image.layer.v1.tar+gzip", &blob);
        let error = decode_first(&layer, &blob, 1024).unwrap_err();
        assert!(error.contains("limit"), "{error}");
    }

    #[test]
    fn an_unsupported_media_type_is_rejected() {
        let layer = descriptor("application/octet-stream", b"x");
        assert!(decode_first(&layer, b"x", 1024).is_err());
    }

    /// A loopback registry serving one manifest and its blobs. It counts the
    /// blob requests so a test can tell a cache hit from a download.
    struct Registry {
        port: u16,
        blob_requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        manifest_requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        authorizations: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        token_requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Registry {
        fn tokens(&self) -> usize {
            self.token_requests
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        fn blobs(&self) -> usize {
            self.blob_requests.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn manifests(&self) -> usize {
            self.manifest_requests
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        /// The `Authorization` header of each manifest request, empty if none.
        fn authorizations(&self) -> Vec<String> {
            self.authorizations.lock().unwrap().clone()
        }
    }

    /// How the stub registry misbehaves.
    #[derive(Default)]
    #[allow(clippy::struct_excessive_bools)]
    struct Faults {
        /// The size the manifest declares for the layers, instead of the real one.
        declared_size: Option<i64>,
        /// The digest the manifest declares for the layers, instead of the real one.
        declared_digest: Option<String>,
        /// Answer this many manifest requests with 503 before succeeding.
        manifest_503s: usize,
        /// Answer this many blob requests with 503 before succeeding.
        blob_503s: usize,
        /// Answer this many blob requests with 200 and the full `Content-Length`,
        /// then close the connection halfway through the body.
        blob_disconnects: usize,
        /// Read manifest requests and never answer.
        stall_manifests: bool,
        /// Answer manifest requests with 404.
        manifest_404: bool,
        /// Answer manifest requests with 401.
        manifest_401: bool,
        /// Answer `/v2/` with a Basic `WWW-Authenticate` challenge, so a client
        /// holding credentials sends them.
        basic_challenge: bool,
        /// Require a Bearer token: `/v2/` and manifests answer 401 with a
        /// challenge naming this stub's `/token` endpoint until one is sent.
        bearer_challenge: bool,
        /// Answer this many token requests with 503 before succeeding.
        token_503s: usize,
        /// Answer every token request with 401.
        token_401: bool,
    }

    /// Takes one pending failure, if any is left.
    fn take_pending(pending: &std::sync::atomic::AtomicUsize) -> bool {
        use std::sync::atomic::Ordering;
        let mut current = pending.load(Ordering::SeqCst);
        while current > 0 {
            match pending.compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
        false
    }

    async fn registry(layers: &[(&str, Vec<u8>)]) -> Registry {
        registry_with(layers, Faults::default()).await
    }

    async fn registry_with(layers: &[(&str, Vec<u8>)], faults: Faults) -> Registry {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let descriptors: Vec<_> = layers
            .iter()
            .map(|(media_type, blob)| {
                let mut descriptor = descriptor(media_type, blob);
                if let Some(size) = faults.declared_size {
                    descriptor.size = size;
                }
                if let Some(digest) = &faults.declared_digest {
                    descriptor.digest.clone_from(digest);
                }
                descriptor
            })
            .collect();
        let manifest_503s = Arc::new(AtomicUsize::new(faults.manifest_503s));
        let blob_503s = Arc::new(AtomicUsize::new(faults.blob_503s));
        let blob_disconnects = Arc::new(AtomicUsize::new(faults.blob_disconnects));
        let (stall_manifests, manifest_404, manifest_401) = (
            faults.stall_manifests,
            faults.manifest_404,
            faults.manifest_401,
        );
        let manifest_requests = Arc::new(AtomicUsize::new(0));
        let manifest_counter = manifest_requests.clone();
        let basic_challenge = faults.basic_challenge;
        let (bearer_challenge, token_401) = (faults.bearer_challenge, faults.token_401);
        let token_503s = Arc::new(AtomicUsize::new(faults.token_503s));
        let token_requests = Arc::new(AtomicUsize::new(0));
        let token_counter = token_requests.clone();
        let recorded_authorizations = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let authorizations = recorded_authorizations.clone();
        let config = b"{}".to_vec();
        let config_descriptor = descriptor("application/vnd.oci.image.config.v1+json", &config);
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": config_descriptor,
            "layers": descriptors,
        }))
        .unwrap();
        let mut blobs: Vec<(String, Vec<u8>)> = layers
            .iter()
            .zip(&descriptors)
            .map(|((_, blob), descriptor)| (descriptor.digest.clone(), blob.clone()))
            .collect();
        blobs.push((config_descriptor.digest.clone(), config));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let blob_requests = Arc::new(AtomicUsize::new(0));
        let counter = blob_requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let manifest = manifest.clone();
                let blobs = blobs.clone();
                let counter = counter.clone();
                let manifest_counter = manifest_counter.clone();
                let authorizations = authorizations.clone();
                let manifest_503s = manifest_503s.clone();
                let blob_503s = blob_503s.clone();
                let blob_disconnects = blob_disconnects.clone();
                let token_503s = token_503s.clone();
                let token_counter = token_counter.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 8192];
                    let read = stream.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                    let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                    let has_basic = request.lines().any(|line| {
                        line.split_once(':').is_some_and(|(name, value)| {
                            name.eq_ignore_ascii_case("authorization")
                                && value.trim().starts_with("Basic ")
                        })
                    });
                    let has_bearer = request.lines().any(|line| {
                        line.split_once(':').is_some_and(|(name, value)| {
                            name.eq_ignore_ascii_case("authorization")
                                && value.trim().starts_with("Bearer ")
                        })
                    });
                    let mut disconnect_mid_body = false;
                    let (status, content_type, body) = if path.starts_with("/token") {
                        token_counter.fetch_add(1, Ordering::SeqCst);
                        if token_401 {
                            ("401 Unauthorized", "text/plain".to_string(), Vec::new())
                        } else if take_pending(&token_503s) {
                            (
                                "503 Service Unavailable",
                                "text/plain".to_string(),
                                Vec::new(),
                            )
                        } else {
                            (
                                "200 OK",
                                "application/json".to_string(),
                                br#"{"token":"stub-token"}"#.to_vec(),
                            )
                        }
                    } else if ((bearer_challenge && !has_bearer) || (basic_challenge && !has_basic))
                        && (path == "/v2/" || path.contains("/manifests/"))
                    {
                        ("401 Unauthorized", "text/plain".to_string(), Vec::new())
                    } else if path == "/v2/" {
                        ("200 OK", "application/json".to_string(), b"{}".to_vec())
                    } else if path.contains("/manifests/") {
                        manifest_counter.fetch_add(1, Ordering::SeqCst);
                        let authorization = request
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("authorization")
                                    .then(|| value.trim().to_string())
                            })
                            .unwrap_or_default();
                        authorizations.lock().unwrap().push(authorization);
                        if stall_manifests {
                            std::future::pending::<()>().await;
                        }
                        if manifest_401 {
                            ("401 Unauthorized", "text/plain".to_string(), Vec::new())
                        } else if manifest_404 {
                            ("404 Not Found", "text/plain".to_string(), Vec::new())
                        } else if take_pending(&manifest_503s) {
                            (
                                "503 Service Unavailable",
                                "text/plain".to_string(),
                                Vec::new(),
                            )
                        } else {
                            (
                                "200 OK",
                                "application/vnd.oci.image.manifest.v1+json".to_string(),
                                manifest,
                            )
                        }
                    } else if let Some((_, body)) = blobs
                        .iter()
                        .find(|(digest, _)| path.ends_with(digest.as_str()))
                    {
                        counter.fetch_add(1, Ordering::SeqCst);
                        if take_pending(&blob_503s) {
                            (
                                "503 Service Unavailable",
                                "text/plain".to_string(),
                                Vec::new(),
                            )
                        } else {
                            disconnect_mid_body = take_pending(&blob_disconnects);
                            (
                                "200 OK",
                                "application/octet-stream".to_string(),
                                body.clone(),
                            )
                        }
                    } else {
                        ("404 Not Found", "text/plain".to_string(), Vec::new())
                    };
                    let digest = format!("sha256:{:x}", Sha256::digest(&body));
                    let challenge = if status.starts_with("401") && !path.starts_with("/token") {
                        if bearer_challenge {
                            format!(
                                "WWW-Authenticate: Bearer realm=\"http://127.0.0.1:{port}/token\",\
                                 service=\"stub\"\r\n"
                            )
                        } else if basic_challenge {
                            "WWW-Authenticate: Basic realm=\"stub\"\r\n".to_string()
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n\
                         {challenge}Content-Length: {}\r\nDocker-Content-Digest: {digest}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    if disconnect_mid_body {
                        let _ = stream.write_all(&body[..body.len() / 2]).await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        Registry {
            port,
            blob_requests,
            manifest_requests,
            authorizations: recorded_authorizations,
            token_requests,
        }
    }

    fn http_client() -> Client {
        Client::new(ClientConfig {
            protocol: oci_client::client::ClientProtocol::Http,
            ..Default::default()
        })
    }

    fn reference(registry: &Registry) -> Reference {
        format!("127.0.0.1:{}/sandbox:test", registry.port)
            .parse()
            .unwrap()
    }

    const GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

    #[tokio::test]
    async fn a_named_file_is_fetched_validated_cached_and_hashed() {
        let layer = gzip(&tar_of_many(&[
            ("vmlinux", &[7u8; 4096]),
            ("Image", b"KERNEL-IMAGE"),
            ("vmlinux.config", b"CONFIG_X=y"),
        ]));
        let registry = registry(&[(GZIP, layer)]).await;
        let cache = tempfile::tempdir().unwrap();
        let cache_path = |digest: &str| cache.path().join(digest.replace(':', "-")).join("Image");
        let validate = |bytes: &[u8]| {
            if bytes.starts_with(b"KERNEL") {
                Ok(())
            } else {
                Err("not a kernel".to_string())
            }
        };
        let spec = FileSpec {
            what: "kernel image",
            entry: Entry::Named("Image"),
            max_bytes: 1 << 20,
            mode: 0o644,
            cache_path: &cache_path,
            validate: &validate,
        };
        let fetch = || async {
            fetch_layer_file(
                &http_client(),
                &reference(&registry),
                &RegistryAuth::Anonymous,
                &spec,
            )
            .await
        };
        let downloads = || {
            registry
                .blob_requests
                .load(std::sync::atomic::Ordering::SeqCst)
        };

        let first = fetch().await.unwrap();
        assert_eq!(std::fs::read(&first.path).unwrap(), b"KERNEL-IMAGE");
        assert_eq!(
            first.sha256,
            format!("{:x}", Sha256::digest(b"KERNEL-IMAGE"))
        );
        assert!(first.layer_digest.starts_with("sha256:"));
        assert_eq!(fetch().await.unwrap(), first);
        assert_eq!(downloads(), 1, "the second fetch must reuse the cache");

        // A cached file that no longer validates is fetched again.
        std::fs::write(&first.path, b"corrupt").unwrap();
        assert_eq!(fetch().await.unwrap(), first);
        assert_eq!(std::fs::read(&first.path).unwrap(), b"KERNEL-IMAGE");
        assert_eq!(downloads(), 2);

        // So is one that still passes the check but no longer matches the
        // hash recorded when it was cached, and one with no recorded hash.
        std::fs::write(&first.path, b"KERNEL-IMAGE-DAMAGED").unwrap();
        assert_eq!(fetch().await.unwrap(), first);
        assert_eq!(std::fs::read(&first.path).unwrap(), b"KERNEL-IMAGE");
        assert_eq!(downloads(), 3);
        std::fs::remove_file(hash_sidecar(&first.path)).unwrap();
        assert_eq!(fetch().await.unwrap(), first);
        assert_eq!(downloads(), 4);
    }

    #[tokio::test]
    async fn an_oversized_cached_file_or_checksum_is_a_miss_that_recovers() {
        let registry = registry(&[(GZIP, gzip(&tar_of("Image", b"KERNEL-IMAGE")))]).await;
        let cache = tempfile::tempdir().unwrap();
        let cache_path = |digest: &str| cache.path().join(digest.replace(':', "-")).join("Image");
        let cap = 4096u64;
        let spec = FileSpec {
            what: "kernel image",
            entry: Entry::Named("Image"),
            max_bytes: cap,
            mode: 0o644,
            cache_path: &cache_path,
            validate: &|bytes| {
                if bytes.starts_with(b"KERNEL") {
                    Ok(())
                } else {
                    Err("not a kernel".to_string())
                }
            },
        };
        let fetch = || async {
            fetch_layer_file(
                &http_client(),
                &reference(&registry),
                &RegistryAuth::Anonymous,
                &spec,
            )
            .await
            .unwrap()
        };
        let downloads = || {
            registry
                .blob_requests
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        let first = fetch().await;
        assert_eq!(downloads(), 1);
        let sidecar = hash_sidecar(&first.path);

        // One byte over the cap, with a checksum that matches it.
        let oversized = vec![b'K'; usize::try_from(cap).unwrap() + 1];
        std::fs::write(&first.path, &oversized).unwrap();
        std::fs::write(&sidecar, format!("{:x}", Sha256::digest(&oversized))).unwrap();
        assert_eq!(fetch().await, first);
        assert_eq!(downloads(), 2, "an oversized artifact is not reused");
        assert_eq!(std::fs::read(&first.path).unwrap(), b"KERNEL-IMAGE");

        // An oversized checksum next to a good artifact.
        std::fs::write(&sidecar, vec![b'0'; 1000]).unwrap();
        assert_eq!(fetch().await, first);
        assert_eq!(downloads(), 3, "an oversized checksum is not reused");
    }

    #[tokio::test]
    async fn a_file_the_validator_rejects_is_not_cached() {
        let registry = registry(&[(GZIP, gzip(&tar_of("Image", b"WRONG")))]).await;
        let cache = tempfile::tempdir().unwrap();
        let cache_path = |digest: &str| cache.path().join(digest.replace(':', "-")).join("Image");
        let error = fetch_layer_file(
            &http_client(),
            &reference(&registry),
            &RegistryAuth::Anonymous,
            &FileSpec {
                what: "kernel image",
                entry: Entry::Named("Image"),
                max_bytes: 1 << 20,
                mode: 0o644,
                cache_path: &cache_path,
                validate: &|_| Err("wrong format".to_string()),
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("wrong format"), "{error}");
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn the_binary_is_fetched_cached_and_not_downloaded_twice() {
        let registry = registry(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))]).await;
        let cache = tempfile::tempdir().unwrap();
        let fetch = || async {
            fetch_sandbox_binary(
                &http_client(),
                &reference(&registry),
                &RegistryAuth::Anonymous,
                cache.path(),
                "test-sandbox",
                1 << 20,
            )
            .await
        };

        let path = fetch().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), ELF);
        assert!(path.starts_with(cache.path().join("openshell/test-sandbox")));
        assert_eq!(fetch().await.unwrap(), path);
        let downloads = registry
            .blob_requests
            .load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(downloads, 1, "the second fetch must reuse the cache");
    }

    #[tokio::test]
    async fn an_explicit_path_wins_and_no_source_is_an_error() {
        let cache = tempfile::tempdir().unwrap();
        let base = || Ok(cache.path().to_path_buf());
        let explicit = Path::new("/opt/openshell-sandbox");

        let resolved = resolve_sandbox_bin(Some(explicit), Some("bad image ref"), base, "t").await;
        assert_eq!(resolved.unwrap(), explicit);

        let error = resolve_sandbox_bin(None, None, base, "t")
            .await
            .unwrap_err();
        assert!(error.contains("sandbox_runtime_path"), "{error}");
        assert!(error.contains("sandbox_runtime_image"), "{error}");

        let error = resolve_sandbox_bin(None, Some("Not A Ref"), base, "t")
            .await
            .unwrap_err();
        assert!(error.contains("invalid sandbox_runtime_image"), "{error}");
    }

    #[tokio::test]
    async fn the_cache_base_is_resolved_only_when_the_image_is_fetched() {
        // A service without HOME or XDG_DATA_HOME cannot resolve a data dir.
        let no_data_dir = || -> Result<PathBuf, String> { panic!("the data dir was looked up") };
        let explicit = Path::new("/opt/openshell-sandbox");

        // An explicit path never looks it up, with or without an image.
        for image in [None, Some("quay.io/example/sandbox:1")] {
            let resolved = resolve_sandbox_bin(Some(explicit), image, no_data_dir, "t").await;
            assert_eq!(resolved.unwrap(), explicit);
        }

        // An image alone does, and a failed lookup is a clear error.
        let error = resolve_sandbox_bin(
            None,
            Some("quay.io/example/sandbox:1"),
            || Err("failed to resolve XDG data dir: no HOME".to_string()),
            "t",
        )
        .await
        .unwrap_err();
        assert!(error.contains("XDG data dir"), "{error}");
    }

    #[tokio::test]
    async fn an_image_with_more_than_one_layer_is_rejected() {
        let layer = gzip(&tar_of("openshell-sandbox", ELF));
        let registry = registry(&[(GZIP, layer.clone()), (GZIP, layer)]).await;
        let cache = tempfile::tempdir().unwrap();

        let error = fetch_sandbox_binary(
            &http_client(),
            &reference(&registry),
            &RegistryAuth::Anonymous,
            cache.path(),
            "test-sandbox",
            1 << 20,
        )
        .await
        .unwrap_err();

        assert!(error.contains("exactly one layer"), "{error}");
    }

    #[tokio::test]
    async fn a_layer_over_the_size_limit_is_rejected_before_download() {
        let registry = registry(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))]).await;
        let cache = tempfile::tempdir().unwrap();

        let error = fetch_sandbox_binary(
            &http_client(),
            &reference(&registry),
            &RegistryAuth::Anonymous,
            cache.path(),
            "test-sandbox",
            8,
        )
        .await
        .unwrap_err();

        assert!(error.contains("limit"), "{error}");
        assert_eq!(registry.blobs(), 0);
    }

    fn fast_policy() -> FetchPolicy {
        FetchPolicy {
            attempts: 3,
            base_delay: Duration::from_millis(10),
            attempt_timeout: Duration::from_millis(300),
            total_timeout: Duration::from_secs(10),
        }
    }

    async fn fetch_with(
        registry: &Registry,
        cache: &Path,
        policy: &FetchPolicy,
    ) -> Result<PathBuf, String> {
        fetch_sandbox_binary_with(
            &http_client(),
            &reference(registry),
            &RegistryAuth::Anonymous,
            cache,
            "test-sandbox",
            1 << 20,
            policy,
        )
        .await
    }

    #[tokio::test]
    async fn a_blob_larger_than_declared_is_cut_off_and_not_retried() {
        let blob = gzip(&tar_of("openshell-sandbox", &vec![b'x'; 8 * 1024]));
        let faults = Faults {
            declared_size: Some(16),
            ..Faults::default()
        };
        let registry = registry_with(&[(GZIP, blob)], faults).await;
        let cache = tempfile::tempdir().unwrap();

        let error = fetch_with(&registry, cache.path(), &fast_policy())
            .await
            .unwrap_err();

        assert!(error.contains("larger than the 16 byte limit"), "{error}");
        assert_eq!(registry.blobs(), 1);
    }

    #[tokio::test]
    async fn a_malformed_layer_digest_is_rejected_before_any_cache_path_exists() {
        for digest in [
            "sha256:../../x",
            "../../x",
            "/etc/passwd",
            "sha256:/etc/passwd",
            "sha256:ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789",
            "sha256:abc",
            "sha512:00",
        ] {
            let blob = gzip(&tar_of("openshell-sandbox", ELF));
            let faults = Faults {
                declared_digest: Some(digest.to_string()),
                ..Faults::default()
            };
            let registry = registry_with(&[(GZIP, blob)], faults).await;
            let cache = tempfile::tempdir().unwrap();

            let error = fetch_with(&registry, cache.path(), &fast_policy())
                .await
                .unwrap_err();

            assert!(error.contains("layer digest"), "{digest}: {error}");
            assert_eq!(registry.blobs(), 0, "{digest}");
            assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn only_a_lowercase_sha256_digest_is_valid() {
        let valid = format!("sha256:{}", "0123456789abcdef".repeat(4));
        assert!(validate_layer_digest(&valid).is_ok());
        assert!(validate_layer_digest(&format!("{valid}0")).is_err());
        assert!(validate_layer_digest(&valid.replace("sha256", "sha512")).is_err());
        assert!(validate_layer_digest(&valid.replace('0', "/")).is_err());
    }

    #[tokio::test]
    async fn a_registry_that_fails_twice_is_retried_to_success() {
        let faults = Faults {
            manifest_503s: 2,
            blob_503s: 2,
            ..Faults::default()
        };
        let registry =
            registry_with(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))], faults).await;
        let cache = tempfile::tempdir().unwrap();

        let path = fetch_with(&registry, cache.path(), &fast_policy())
            .await
            .unwrap();

        assert_eq!(std::fs::read(path).unwrap(), ELF);
        assert_eq!(registry.manifests(), 3);
        assert_eq!(registry.blobs(), 3);
    }

    #[tokio::test]
    async fn a_registry_that_drops_the_connection_mid_body_is_retried_to_success() {
        let faults = Faults {
            blob_disconnects: 1,
            ..Faults::default()
        };
        let registry =
            registry_with(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))], faults).await;
        let cache = tempfile::tempdir().unwrap();

        let path = fetch_with(&registry, cache.path(), &fast_policy())
            .await
            .unwrap();

        assert_eq!(std::fs::read(path).unwrap(), ELF);
        assert_eq!(registry.blobs(), 2);
    }

    #[tokio::test]
    async fn a_registry_that_keeps_failing_gives_up_after_the_attempts() {
        let faults = Faults {
            manifest_503s: 10,
            ..Faults::default()
        };
        let registry =
            registry_with(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))], faults).await;
        let cache = tempfile::tempdir().unwrap();

        let error = fetch_with(&registry, cache.path(), &fast_policy())
            .await
            .unwrap_err();

        assert!(error.contains("after 3 attempts"), "{error}");
        assert_eq!(registry.manifests(), 3);
    }

    #[tokio::test]
    async fn a_stalled_registry_times_out_each_attempt() {
        let faults = Faults {
            stall_manifests: true,
            ..Faults::default()
        };
        let registry =
            registry_with(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))], faults).await;
        let cache = tempfile::tempdir().unwrap();

        let error = fetch_with(&registry, cache.path(), &fast_policy())
            .await
            .unwrap_err();

        assert!(error.contains("timed out"), "{error}");
        assert_eq!(registry.manifests(), 3);
    }

    #[tokio::test]
    async fn the_total_timeout_bounds_all_attempts() {
        let faults = Faults {
            stall_manifests: true,
            ..Faults::default()
        };
        let registry =
            registry_with(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))], faults).await;
        let cache = tempfile::tempdir().unwrap();
        let policy = FetchPolicy {
            attempt_timeout: Duration::from_secs(30),
            total_timeout: Duration::from_millis(200),
            ..fast_policy()
        };

        let error = fetch_with(&registry, cache.path(), &policy)
            .await
            .unwrap_err();

        assert!(error.contains("timed out after"), "{error}");
        assert_eq!(registry.manifests(), 1);
    }

    #[tokio::test]
    async fn a_missing_image_is_not_retried() {
        let faults = Faults {
            manifest_404: true,
            ..Faults::default()
        };
        let registry =
            registry_with(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))], faults).await;
        let cache = tempfile::tempdir().unwrap();

        let error = fetch_with(&registry, cache.path(), &fast_policy())
            .await
            .unwrap_err();

        assert!(!error.contains("attempts"), "{error}");
        assert_eq!(registry.manifests(), 1);
    }

    #[tokio::test]
    async fn a_rejected_login_points_at_the_registry_credentials_and_is_not_retried() {
        let faults = Faults {
            manifest_401: true,
            ..Faults::default()
        };
        let registry =
            registry_with(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))], faults).await;
        let cache = tempfile::tempdir().unwrap();

        let error = fetch_with(&registry, cache.path(), &fast_policy())
            .await
            .unwrap_err();

        assert!(error.contains("OPENSHELL_REGISTRY_TOKEN"), "{error}");
        assert!(error.contains("OPENSHELL_REGISTRY_USERNAME"), "{error}");
        assert!(error.contains("OPENSHELL_REGISTRY_HOSTS"), "{error}");
        assert!(!error.contains('\\'), "{error}");
        assert_eq!(registry.manifests(), 1);
    }

    #[tokio::test]
    async fn a_blob_that_does_not_match_its_digest_is_not_retried() {
        let blob = gzip(&tar_of("openshell-sandbox", ELF));
        let faults = Faults {
            declared_digest: Some(format!("sha256:{}", "0".repeat(64))),
            ..Faults::default()
        };
        let registry = registry_with(&[(GZIP, blob)], faults).await;
        let cache = tempfile::tempdir().unwrap();

        let error = fetch_with(&registry, cache.path(), &fast_policy())
            .await
            .unwrap_err();

        assert!(!error.contains("attempts"), "{error}");
        assert_eq!(registry.blobs(), 1);
    }

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        }
    }

    #[test]
    fn credentials_go_only_to_a_registry_listed_in_the_hosts_variable() {
        let listed = &[
            ("OPENSHELL_REGISTRY_TOKEN", "t"),
            (
                "OPENSHELL_REGISTRY_HOSTS",
                " Registry.Example.com , other:5000,",
            ),
        ];
        let RegistryAuth::Basic(user, token) =
            registry_auth_from("registry.example.com", env(listed))
        else {
            panic!("a listed host gets the credential");
        };
        assert_eq!((user.as_str(), token.as_str()), ("__token__", "t"));
        assert!(matches!(
            registry_auth_from("other:5000", env(listed)),
            RegistryAuth::Basic(..)
        ));

        // A public registry, a different port and a substring are not listed.
        for registry in ["docker.io", "other:5001", "example.com", "other", ""] {
            assert!(
                matches!(
                    registry_auth_from(registry, env(listed)),
                    RegistryAuth::Anonymous
                ),
                "{registry}"
            );
        }
    }

    #[test]
    fn without_a_token_or_a_host_list_the_pull_is_anonymous() {
        let anonymous = |pairs| {
            matches!(
                registry_auth_from("registry.example.com", env(pairs)),
                RegistryAuth::Anonymous
            )
        };
        assert!(anonymous(&[]));
        assert!(anonymous(&[("OPENSHELL_REGISTRY_TOKEN", "t")]));
        assert!(anonymous(&[
            ("OPENSHELL_REGISTRY_TOKEN", "t"),
            ("OPENSHELL_REGISTRY_HOSTS", " , "),
        ]));
        assert!(anonymous(&[
            ("OPENSHELL_REGISTRY_TOKEN", ""),
            ("OPENSHELL_REGISTRY_HOSTS", "registry.example.com"),
        ]));
        assert!(anonymous(&[(
            "OPENSHELL_REGISTRY_HOSTS",
            "registry.example.com"
        )]));
    }

    #[test]
    fn the_username_defaults_to_a_placeholder_and_can_be_set() {
        let RegistryAuth::Basic(user, _) = registry_auth_from(
            "r.io",
            env(&[
                ("OPENSHELL_REGISTRY_TOKEN", "t"),
                ("OPENSHELL_REGISTRY_HOSTS", "r.io"),
                ("OPENSHELL_REGISTRY_USERNAME", "me"),
            ]),
        ) else {
            panic!("expected basic auth");
        };
        assert_eq!(user, "me");
    }

    #[tokio::test]
    async fn a_listed_registry_receives_the_credential_and_others_do_not() {
        let blob = gzip(&tar_of("openshell-sandbox", ELF));
        let faults = || Faults {
            basic_challenge: true,
            ..Faults::default()
        };
        let hosts = |registry: &Registry| format!("127.0.0.1:{}", registry.port);

        // Listed: the manifest request carries the Basic credential.
        let registry = registry_with(&[(GZIP, blob.clone())], faults()).await;
        let cache = tempfile::tempdir().unwrap();
        let listed = hosts(&registry);
        let lookup = |name: &str| match name {
            "OPENSHELL_REGISTRY_TOKEN" => Some("secret".to_string()),
            "OPENSHELL_REGISTRY_HOSTS" => Some(listed.clone()),
            _ => None,
        };
        let auth = registry_auth_from(reference(&registry).registry(), lookup);
        fetch_sandbox_binary_with(
            &http_client(),
            &reference(&registry),
            &auth,
            cache.path(),
            "test-sandbox",
            1 << 20,
            &fast_policy(),
        )
        .await
        .unwrap();
        // oci-client 0.19 sends a request without credentials first and answers
        // the challenge, so an empty value is the anonymous first attempt.
        let sent: Vec<_> = registry
            .authorizations()
            .into_iter()
            .filter(|value| !value.is_empty())
            .collect();
        assert!(
            sent.iter().all(|value| value.starts_with("Basic ")),
            "{sent:?}"
        );
        assert!(!sent.is_empty());

        // Not listed: the pull stays anonymous, the registry refuses it, and no
        // credential is sent.
        let registry = registry_with(&[(GZIP, blob)], faults()).await;
        let cache = tempfile::tempdir().unwrap();
        let lookup = |name: &str| match name {
            "OPENSHELL_REGISTRY_TOKEN" => Some("secret".to_string()),
            "OPENSHELL_REGISTRY_HOSTS" => Some("registry.example.com".to_string()),
            _ => None,
        };
        let auth = registry_auth_from(reference(&registry).registry(), lookup);
        assert!(matches!(auth, RegistryAuth::Anonymous));
        fetch_sandbox_binary_with(
            &http_client(),
            &reference(&registry),
            &auth,
            cache.path(),
            "test-sandbox",
            1 << 20,
            &fast_policy(),
        )
        .await
        .unwrap_err();
        let sent = registry.authorizations();
        assert!(sent.iter().all(String::is_empty), "{sent:?}");
    }

    #[test]
    fn a_blank_or_malformed_image_reference_is_rejected_without_io() {
        for bad in [
            "",
            "   ",
            "not a reference",
            "quay.io/x@sha256:abc",
            "quay.io/x:",
        ] {
            let error = parse_sandbox_image(bad).unwrap_err();
            assert!(error.contains("sandbox_runtime_image"), "{bad:?}: {error}");
        }
        let reference = parse_sandbox_image("quay.io/example/sandbox:1").unwrap();
        assert_eq!(reference.registry(), "quay.io");
    }

    #[tokio::test]
    async fn resolving_an_explicit_path_ignores_a_bad_image() {
        let path = Path::new("/some/openshell-sandbox");
        let resolved = resolve_sandbox_bin(
            Some(path),
            Some("not a reference"),
            || Err("cache must not be needed".to_string()),
            "test-sandbox",
        )
        .await
        .unwrap();
        assert_eq!(resolved, path);
    }

    #[test]
    fn a_token_service_failure_is_retried_unless_it_is_an_authorization_failure() {
        let failure = |status| OciDistributionError::AuthenticationFailure {
            status,
            reason: "token service".to_string(),
        };
        for status in [408, 425, 429, 500, 503] {
            assert!(
                matches!(classify(&failure(status)), Failure::Retry(_)),
                "{status}"
            );
        }
        for status in [401, 403, 404] {
            let Failure::Fatal(message) = classify(&failure(status)) else {
                panic!("{status} must be final");
            };
            assert!(message.contains("OPENSHELL_REGISTRY_TOKEN"), "{message}");
        }
    }

    #[tokio::test]
    async fn a_token_service_that_fails_once_is_retried_to_success() {
        let faults = Faults {
            bearer_challenge: true,
            token_503s: 1,
            ..Faults::default()
        };
        let registry =
            registry_with(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))], faults).await;
        let cache = tempfile::tempdir().unwrap();

        let path = fetch_with(&registry, cache.path(), &fast_policy())
            .await
            .unwrap();

        assert_eq!(std::fs::read(path).unwrap(), ELF);
        assert!(registry.tokens() >= 2, "{}", registry.tokens());
    }

    #[tokio::test]
    async fn a_token_service_that_rejects_the_login_is_not_retried() {
        let faults = Faults {
            bearer_challenge: true,
            token_401: true,
            ..Faults::default()
        };
        let registry =
            registry_with(&[(GZIP, gzip(&tar_of("openshell-sandbox", ELF)))], faults).await;
        let cache = tempfile::tempdir().unwrap();

        let error = fetch_with(&registry, cache.path(), &fast_policy())
            .await
            .unwrap_err();

        assert!(error.contains("OPENSHELL_REGISTRY_TOKEN"), "{error}");
        assert!(!error.contains("attempts"), "{error}");
        assert_eq!(registry.tokens(), 1);
    }

    #[test]
    fn a_throttled_response_with_an_oci_error_body_is_retried() {
        let error = |code| OciDistributionError::RegistryError {
            code,
            envelope: oci_client::errors::OciEnvelope {
                errors: vec![oci_client::errors::OciError {
                    code: oci_client::errors::OciErrorCode::Toomanyrequests,
                    message: "slow down".to_string(),
                    detail: serde_json::Value::Null,
                }],
            },
            url: "https://registry.example.com/v2/x/manifests/latest".to_string(),
        };

        assert!(matches!(classify(&error(429)), Failure::Retry(_)));
        assert!(matches!(classify(&error(503)), Failure::Retry(_)));
        assert!(matches!(classify(&error(404)), Failure::Fatal(_)));
    }

    #[test]
    fn a_layer_with_more_than_one_entry_is_rejected() {
        let mut archive = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut archive);
            for (name, bytes) in [("openshell-sandbox", ELF), ("extra", b"data")] {
                let mut header = tar::Header::new_gnu();
                header.set_path(name).unwrap();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append(&header, bytes).unwrap();
            }
            builder.finish().unwrap();
        }
        let blob = gzip(&archive);
        let layer = descriptor(GZIP, &blob);

        let error = decode_first(&layer, &blob, 1 << 20).unwrap_err();

        assert!(error.contains("exactly one file"), "{error}");
    }

    #[test]
    fn the_platform_resolver_picks_the_linux_manifest_for_the_architecture() {
        let entry = |os: &str, arch: &str, digest: &str| -> ImageIndexEntry {
            serde_json::from_value(serde_json::json!({
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": digest,
                "size": 1,
                "platform": {"os": os, "architecture": arch},
            }))
            .unwrap()
        };
        let manifests = [
            entry("windows", "amd64", "sha256:win"),
            entry("linux", "arm64", "sha256:arm"),
            entry("linux", "amd64", "sha256:amd"),
        ];
        assert_eq!(
            linux_platform_resolver(&manifests, "amd64").as_deref(),
            Some("sha256:amd")
        );
        assert_eq!(
            linux_platform_resolver(&manifests, "arm64").as_deref(),
            Some("sha256:arm")
        );
        assert_eq!(linux_platform_resolver(&manifests, "riscv64"), None);
    }
}
