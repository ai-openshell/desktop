// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! A registry client whose HTTP transport bounds every response body that
//! `oci-client` reads into memory.
//!
//! `oci-client` buffers manifests, image indexes, token responses and error
//! bodies whole, with no size limit. A hostile or compromised registry or
//! token service can answer with a huge or endless body and exhaust the
//! memory of the driver. [`bounded_client`] builds a client whose transport
//! limits those bodies while they are read:
//!
//! - A successful response is limited to [`ResponseLimits::metadata`] bytes.
//!   A longer body fails with [`ResponseTooLarge`]: before anything is read
//!   when the declared length is already over the limit, otherwise as soon as
//!   the bytes received pass the limit, also when no length is declared. The
//!   error is final and must not be retried.
//! - Any other response (an error status or a redirect that is not followed)
//!   is cut at [`ResponseLimits::error_body`] bytes, and the connection is
//!   closed. The client still sees the real status and builds its usual error
//!   from it, so retries still depend on the status. The body is only used as
//!   the diagnostic text of that error.
//! - A successful layer download made through [`pull_blob`] is not limited
//!   here. It streams to the writer of the caller, which bounds it.
//!
//! Responses are classified by the request the client sends, never by the
//! response or the URL path, which the registry controls. A request is a layer
//! download only when it is a `GET` sent while [`pull_blob`] runs. A token
//! request, which `oci-client` marks with [`NoRedirect`], never is, also when
//! the layer download sends it. The mark is a Tokio task-local, read when the
//! request is sent: a request sent from another task does not see it and is
//! limited, so a mistake fails closed.
//!
//! # Parity with the default transport
//!
//! [`Client::new_with_transport`] replaces the transport that [`Client::new`]
//! builds from [`ClientConfig`], and `oci-client` does not export that
//! builder. [`bounded_client`] builds the same transport as `oci-client`
//! 0.19.0 does (`transport::native`): two reqwest clients with the user agent,
//! certificate options, timeouts and proxies of the configuration, one that
//! follows redirects and one that never does, used for requests marked
//! [`NoRedirect`], and the final URL of each response in an [`EffectiveUrl`]
//! extension, which the client uses for its origin checks.
//!
//! This copy must be kept in step with `oci-client`, and the dependency
//! accepts any 0.19 release. On every upgrade, compare it with the transport
//! of the new release. A new [`ClientConfig`] field stops the build in the
//! test `every_client_config_field_is_reviewed_for_transport_parity`, but a
//! change in how an existing field is applied, or a new transport behaviour,
//! is found only by that comparison. `accept_invalid_hostnames` exists only
//! with the `native-tls` feature of `oci-client`, which this workspace does
//! not use.
//!
//! # Layer URLs from the manifest
//!
//! A layer descriptor may list alternate `urls` ("foreign" layers, deprecated
//! in the OCI image specification 1.1). When the registry does not serve the
//! blob, `oci-client` tries them without credentials, inside [`pull_blob`].
//! Like registry layers, their successful responses are streamed and not
//! limited here, and their contents are checked against the layer digest.
//! `oci-client` does not read their error bodies.

use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use http::Method;
use http_body::{Body as HttpBody, Frame, SizeHint};
use oci_client::Reference;
use oci_client::client::{AsLayerDescriptor, Certificate, Client, ClientConfig};
use oci_client::errors::OciDistributionError;
use oci_client::transport::{
    Body, BoxError, EffectiveUrl, NoRedirect, Request, Response, Transport,
};
use tokio::io::AsyncWrite;
use tower::util::BoxCloneSyncService;
use tower::{ServiceExt as _, service_fn};

/// The default limit for a manifest, an image index or a token response.
///
/// It is the manifest limit of Docker Distribution and containerd. Real
/// manifests and indexes are a few kilobytes, token responses smaller.
pub const DEFAULT_MAX_METADATA_BYTES: u64 = 4 * 1024 * 1024;

/// The default limit for the body of a response that is not successful.
///
/// An OCI error body is a short JSON document. It ends up in error messages
/// and logs, so it is kept much smaller than the metadata limit.
pub const DEFAULT_MAX_ERROR_BODY_BYTES: u64 = 64 * 1024;

/// How many bytes of a registry response the client may read into memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResponseLimits {
    /// Limit for a successful response that is not a layer download. A
    /// longer body fails with [`ResponseTooLarge`].
    pub metadata: u64,
    /// Limit for a response that is not successful. A longer body is cut.
    pub error_body: u64,
}

impl Default for ResponseLimits {
    fn default() -> Self {
        Self {
            metadata: DEFAULT_MAX_METADATA_BYTES,
            error_body: DEFAULT_MAX_ERROR_BODY_BYTES,
        }
    }
}

/// A successful registry response is longer than [`ResponseLimits::metadata`].
///
/// The client returns it as [`OciDistributionError::TransportError`]; use
/// [`response_too_large`] to find it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResponseTooLarge {
    limit: u64,
}

impl ResponseTooLarge {
    /// An error for the limit of `limit` bytes.
    pub const fn new(limit: u64) -> Self {
        Self { limit }
    }

    /// The limit that the response passed, in bytes.
    pub const fn limit(&self) -> u64 {
        self.limit
    }
}

impl std::fmt::Display for ResponseTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "registry response is larger than the {} byte limit",
            self.limit
        )
    }
}

impl std::error::Error for ResponseTooLarge {}

/// Returns the [`ResponseTooLarge`] that caused `error`, if any.
pub fn response_too_large(error: &OciDistributionError) -> Option<&ResponseTooLarge> {
    if let OciDistributionError::TransportError(source) = error {
        source.downcast_ref()
    } else {
        None
    }
}

/// Builds a client for `config` whose transport bounds what it reads into
/// memory to `limits`.
///
/// Download layers with [`pull_blob`], not with [`Client::pull_blob`], or
/// layers longer than [`ResponseLimits::metadata`] fail.
///
/// Unlike [`Client::new`], which falls back to a client without the
/// configuration when its transport cannot be built, this returns the error.
pub fn bounded_client(
    config: ClientConfig,
    limits: ResponseLimits,
) -> Result<Client, OciDistributionError> {
    let transport = limit_responses(reqwest_transport(&config)?, limits);
    Ok(Client::new_with_transport(config, transport))
}

tokio::task_local! {
    /// Set while [`pull_blob`] runs.
    static LAYER_DOWNLOAD: ();
}

/// Pulls one layer with [`Client::pull_blob`], without the metadata limit on
/// the successful download, which streams to `out`. Token requests and error
/// responses stay limited. `out` must bound what it accepts.
pub async fn pull_blob<T>(
    client: &Client,
    image: &Reference,
    layer: impl AsLayerDescriptor + Send + Sync,
    out: T,
) -> Result<(), OciDistributionError>
where
    T: AsyncWrite + Send,
{
    LAYER_DOWNLOAD
        .scope((), client.pull_blob(image, layer, out))
        .await
}

/// Whether the request that is being sent belongs to a layer download.
fn is_layer_download(request: &Request) -> bool {
    LAYER_DOWNLOAD.try_with(|()| ()).is_ok()
        && request.method() == Method::GET
        && request.extensions().get::<NoRedirect>().is_none()
}

/// Wraps `inner` so that the body of each response is bounded as the module
/// documentation describes.
fn limit_responses(inner: Transport, limits: ResponseLimits) -> Transport {
    BoxCloneSyncService::new(service_fn(move |request: Request| {
        // Decided now, while the task that sends the request is polled.
        let layer_download = is_layer_download(&request);
        let inner = inner.clone();
        async move {
            let response = inner.oneshot(request).await?;
            let limit = if !response.status().is_success() {
                Some((Overflow::Truncate, limits.error_body))
            } else if layer_download {
                None
            } else {
                Some((Overflow::Fail, limits.metadata))
            };
            Ok::<Response, BoxError>(match limit {
                Some((overflow, limit)) => {
                    response.map(|body| Body::wrap(LimitedBody::new(body, overflow, limit)))
                }
                None => response,
            })
        }
    }))
}

/// The default transport of `oci-client` 0.19.0, built for `config`.
fn reqwest_transport(config: &ClientConfig) -> Result<Transport, OciDistributionError> {
    let client = client_builder(config)?.build()?;
    let no_redirect = client_builder(config)?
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

/// The reqwest configuration that `oci-client` 0.19.0 applies to both of its
/// clients.
fn client_builder(config: &ClientConfig) -> Result<reqwest::ClientBuilder, OciDistributionError> {
    let mut builder = reqwest::Client::builder()
        .user_agent(config.user_agent)
        .danger_accept_invalid_certs(config.accept_invalid_certificates);
    if !config.tls_certs_only.is_empty() {
        builder = builder.tls_certs_only(certificates(&config.tls_certs_only)?);
    }
    builder = builder.tls_certs_merge(certificates(&config.extra_root_certificates)?);
    if let Some(timeout) = config.read_timeout {
        builder = builder.read_timeout(timeout);
    }
    if let Some(timeout) = config.connect_timeout {
        builder = builder.connect_timeout(timeout);
    }
    let no_proxy = || {
        config
            .no_proxy
            .as_deref()
            .and_then(reqwest::NoProxy::from_string)
    };
    if let Some(proxy) = &config.https_proxy {
        builder = builder.proxy(reqwest::Proxy::https(proxy)?.no_proxy(no_proxy()));
    }
    if let Some(proxy) = &config.http_proxy {
        builder = builder.proxy(reqwest::Proxy::http(proxy)?.no_proxy(no_proxy()));
    }
    Ok(builder)
}

fn certificates(
    certificates: &[Certificate],
) -> Result<Vec<reqwest::Certificate>, OciDistributionError> {
    certificates
        .iter()
        .map(reqwest::Certificate::try_from)
        .collect()
}

/// What a [`LimitedBody`] does with bytes over its limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Overflow {
    /// Fail with [`ResponseTooLarge`].
    Fail,
    /// End the body at the limit.
    Truncate,
}

/// A response body that never yields more than `limit` data bytes.
///
/// The inner body is dropped, which closes the connection, as soon as the
/// limit is passed or the body ends. Errors and trailers of the inner body
/// pass through unchanged; trailers are not counted.
struct LimitedBody {
    inner: Option<Body>,
    overflow: Overflow,
    limit: u64,
    /// Bytes that may still be yielded.
    remaining: u64,
}

impl LimitedBody {
    const fn new(inner: Body, overflow: Overflow, limit: u64) -> Self {
        Self {
            inner: Some(inner),
            overflow,
            limit,
            remaining: limit,
        }
    }

    fn too_large(&mut self) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        self.inner = None;
        Poll::Ready(Some(Err(Box::new(ResponseTooLarge::new(self.limit)))))
    }

    fn end(&mut self) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        self.inner = None;
        Poll::Ready(None)
    }
}

impl HttpBody for LimitedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Ready(None);
        };
        match this.overflow {
            // A declared length over the limit fails before anything is read.
            Overflow::Fail if inner.size_hint().lower() > this.remaining => {
                return this.too_large();
            }
            // Nothing more may be yielded: stop reading.
            Overflow::Truncate if this.remaining == 0 => return this.end(),
            _ => {}
        }
        // The state changes only once a frame has arrived, so a read that is
        // cancelled while it waits loses nothing.
        let frame = match ready!(Pin::new(inner).poll_frame(cx)) {
            Some(Ok(frame)) => frame,
            Some(Err(error)) => return Poll::Ready(Some(Err(error))),
            None => return this.end(),
        };
        let data = match frame.into_data() {
            Ok(data) => data,
            Err(trailers) => return Poll::Ready(Some(Ok(trailers))),
        };
        let length = u64::try_from(data.len()).unwrap_or(u64::MAX);
        if length <= this.remaining {
            this.remaining -= length;
            return Poll::Ready(Some(Ok(Frame::data(data))));
        }
        match this.overflow {
            Overflow::Fail => this.too_large(),
            Overflow::Truncate => {
                // `remaining` is below `data.len()`, so it fits in a usize.
                let keep = usize::try_from(this.remaining).unwrap_or(data.len());
                this.remaining = 0;
                this.inner = None;
                Poll::Ready(Some(Ok(Frame::data(data.slice(..keep)))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.as_ref().is_none_or(|inner| {
            (self.overflow == Overflow::Truncate && self.remaining == 0) || inner.is_end_stream()
        })
    }

    fn size_hint(&self) -> SizeHint {
        let Some(inner) = &self.inner else {
            return SizeHint::with_exact(0);
        };
        if self.overflow == Overflow::Truncate && self.remaining == 0 {
            return SizeHint::with_exact(0);
        }
        let declared = inner.size_hint();
        let upper = declared
            .upper()
            .map_or(self.remaining, |upper| upper.min(self.remaining));
        let mut hint = SizeHint::new();
        hint.set_upper(upper);
        hint.set_lower(declared.lower().min(upper));
        hint
    }
}

#[cfg(test)]
#[path = "oci_transport_tests.rs"]
mod tests;
