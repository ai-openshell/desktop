// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::{HeaderMap, StatusCode};
use http_body_util::BodyExt as _;
use oci_client::RegistryOperation;
use oci_client::client::{CertificateEncoding, ClientProtocol};
use oci_client::secrets::RegistryAuth;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};

const SMALL: ResponseLimits = ResponseLimits {
    metadata: 1024,
    error_body: 256,
};

// ---------------------------------------------------------------------------
// The limiting layer, with an instrumented inner body.
// ---------------------------------------------------------------------------

/// What the transport pulled from an [`Instrumented`] body.
#[derive(Clone, Default)]
struct Pulled {
    frames: Arc<AtomicUsize>,
    bytes: Arc<AtomicU64>,
    dropped: Arc<AtomicBool>,
}

impl Pulled {
    fn frames(&self) -> usize {
        self.frames.load(Ordering::SeqCst)
    }

    fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::SeqCst)
    }

    fn dropped(&self) -> bool {
        self.dropped.load(Ordering::SeqCst)
    }
}

/// A body of `frames` frames of `frame_len` bytes, or endless frames when
/// `frames` is `None`. With `declared` it reports its exact length, as a body
/// with a `Content-Length` does; otherwise it reports none, as a chunked body
/// does.
struct Instrumented {
    frame: Bytes,
    frames: Option<usize>,
    declared: bool,
    trailers: Option<HeaderMap>,
    pulled: Pulled,
}

impl Instrumented {
    fn body(frame_len: usize, frames: Option<usize>, declared: bool, pulled: &Pulled) -> Body {
        Body::wrap(Self {
            frame: Bytes::from(vec![b'x'; frame_len]),
            frames,
            declared,
            trailers: None,
            pulled: pulled.clone(),
        })
    }
}

impl HttpBody for Instrumented {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        if this.frames == Some(0) {
            return Poll::Ready(this.trailers.take().map(|t| Ok(Frame::trailers(t))));
        }
        if let Some(frames) = &mut this.frames {
            *frames -= 1;
        }
        this.pulled.frames.fetch_add(1, Ordering::SeqCst);
        this.pulled
            .bytes
            .fetch_add(u64::try_from(this.frame.len()).unwrap(), Ordering::SeqCst);
        Poll::Ready(Some(Ok(Frame::data(this.frame.clone()))))
    }

    fn size_hint(&self) -> SizeHint {
        match self.frames {
            Some(frames) if self.declared => {
                SizeHint::with_exact(u64::try_from(frames * self.frame.len()).unwrap())
            }
            _ => SizeHint::default(),
        }
    }
}

impl Drop for Instrumented {
    fn drop(&mut self) {
        self.pulled.dropped.store(true, Ordering::SeqCst);
    }
}

/// A transport that answers every request with `status` and a body from
/// `body`, wrapped in the limiting layer.
fn limited(
    status: StatusCode,
    body: impl Fn() -> Body + Clone + Send + Sync + 'static,
    limits: ResponseLimits,
) -> Transport {
    let inner = BoxCloneSyncService::new(service_fn(move |_request: Request| {
        let body = body.clone();
        async move {
            // Let other futures of the task run in between.
            tokio::task::yield_now().await;
            let mut response = http::Response::new(body());
            *response.status_mut() = status;
            Ok::<_, BoxError>(response)
        }
    }));
    limit_responses(inner, limits)
}

fn request(method: Method, path: &str, no_redirect: bool) -> Request {
    let mut request = http::Request::builder()
        .method(method)
        .uri(format!("http://registry.test{path}"))
        .body(Body::empty())
        .unwrap();
    if no_redirect {
        request.extensions_mut().insert(NoRedirect);
    }
    request
}

async fn send(transport: &Transport, request: Request) -> Response {
    transport.clone().oneshot(request).await.unwrap()
}

async fn read(transport: &Transport, request: Request) -> Result<Bytes, BoxError> {
    let response = send(transport, request).await;
    Ok(response.into_body().collect().await?.to_bytes())
}

async fn get(transport: &Transport) -> Result<Bytes, BoxError> {
    read(
        transport,
        request(Method::GET, "/v2/x/manifests/latest", false),
    )
    .await
}

/// Runs `future` as [`pull_blob`] runs the layer download.
async fn as_layer_download<F: Future + Send>(future: F) -> F::Output {
    LAYER_DOWNLOAD.scope((), future).await
}

fn assert_too_large(error: &BoxError, limit: u64) {
    assert_eq!(
        error.downcast_ref::<ResponseTooLarge>(),
        Some(&ResponseTooLarge::new(limit)),
        "{error}"
    );
}

#[tokio::test]
async fn a_declared_length_over_the_limit_fails_before_any_frame_is_read() {
    let pulled = Pulled::default();
    let p = pulled.clone();
    let transport = limited(
        StatusCode::OK,
        move || Instrumented::body(1, Some(1025), true, &p),
        SMALL,
    );

    let error = get(&transport).await.unwrap_err();

    assert_too_large(&error, 1024);
    assert_eq!(pulled.frames(), 0);
    assert!(pulled.dropped());
}

#[tokio::test]
async fn bodies_up_to_the_limit_pass_and_one_byte_more_fails() {
    for declared in [true, false] {
        for (length, fits) in [(0, true), (1023, true), (1024, true), (1025, false)] {
            let pulled = Pulled::default();
            let p = pulled.clone();
            let transport = limited(
                StatusCode::OK,
                move || Instrumented::body(1, Some(length), declared, &p),
                SMALL,
            );

            let result = get(&transport).await;

            if fits {
                assert_eq!(result.unwrap().len(), length, "declared={declared}");
            } else {
                assert_too_large(&result.unwrap_err(), 1024);
                // A chunked body is read up to the byte that passes the limit.
                let expected = if declared { 0 } else { 1025 };
                assert_eq!(pulled.bytes(), expected, "declared={declared}");
            }
        }
    }
}

#[tokio::test]
async fn a_frame_that_crosses_the_limit_is_not_yielded() {
    let pulled = Pulled::default();
    let p = pulled.clone();
    let transport = limited(
        StatusCode::OK,
        move || Instrumented::body(300, None, false, &p),
        SMALL,
    );
    let mut body = send(&transport, request(Method::GET, "/v2/x/manifests/a", false))
        .await
        .into_body();

    let mut yielded = 0;
    let error = loop {
        match body.frame().await.unwrap() {
            Ok(frame) => yielded += frame.into_data().unwrap().len(),
            Err(error) => break error,
        }
    };

    assert_too_large(&error, 1024);
    assert_eq!(yielded, 900);
    assert_eq!(pulled.frames(), 4);
    assert!(pulled.dropped(), "the connection is released at once");
    assert!(body.frame().await.is_none());
    assert!(body.is_end_stream());
}

#[tokio::test]
async fn an_endless_chunked_body_is_stopped_at_the_limit() {
    let pulled = Pulled::default();
    let p = pulled.clone();
    let transport = limited(
        StatusCode::OK,
        move || Instrumented::body(100, None, false, &p),
        SMALL,
    );

    let error = get(&transport).await.unwrap_err();

    assert_too_large(&error, 1024);
    assert_eq!(pulled.frames(), 11);
    assert!(pulled.dropped());
}

#[tokio::test]
async fn an_error_body_is_cut_at_its_limit_and_reading_stops() {
    let pulled = Pulled::default();
    let p = pulled.clone();
    let transport = limited(
        StatusCode::SERVICE_UNAVAILABLE,
        move || Instrumented::body(100, None, false, &p),
        SMALL,
    );

    let response = send(
        &transport,
        request(Method::GET, "/v2/x/blobs/sha256:a", false),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = response.into_body().collect().await.unwrap().to_bytes();

    assert_eq!(body.len(), 256);
    assert_eq!(pulled.frames(), 3);
    assert!(pulled.dropped());
}

#[tokio::test]
async fn an_error_body_of_exactly_the_limit_is_kept_whole_without_reading_more() {
    let pulled = Pulled::default();
    let p = pulled.clone();
    let transport = limited(
        StatusCode::NOT_FOUND,
        move || Instrumented::body(1, None, false, &p),
        SMALL,
    );

    let body = get(&transport).await.unwrap();

    assert_eq!(body.len(), 256);
    assert_eq!(pulled.frames(), 256);
}

#[tokio::test]
async fn a_cut_error_body_reports_a_bounded_size_and_its_end() {
    let pulled = Pulled::default();
    let p = pulled.clone();
    let transport = limited(
        StatusCode::INTERNAL_SERVER_ERROR,
        move || Instrumented::body(1000, Some(10), true, &p),
        SMALL,
    );
    let mut body = send(&transport, request(Method::GET, "/v2/", false))
        .await
        .into_body();

    assert_eq!(body.size_hint().upper(), Some(256));
    assert_eq!(body.size_hint().lower(), 256);
    let frame = body.frame().await.unwrap().unwrap();
    assert_eq!(frame.into_data().unwrap().len(), 256);
    assert!(body.is_end_stream());
    assert_eq!(body.size_hint().exact(), Some(0));
    assert!(body.frame().await.is_none());
    assert!(pulled.dropped());
}

#[tokio::test]
async fn a_declared_error_body_over_the_limit_is_still_read_up_to_the_limit() {
    // An error response is never failed, so the status is never lost.
    let pulled = Pulled::default();
    let p = pulled.clone();
    let transport = limited(
        StatusCode::TOO_MANY_REQUESTS,
        move || Instrumented::body(64, Some(1000), true, &p),
        SMALL,
    );

    let body = get(&transport).await.unwrap();

    assert_eq!(body.len(), 256);
    assert_eq!(pulled.frames(), 4);
}

#[tokio::test]
async fn a_layer_download_is_not_limited() {
    let pulled = Pulled::default();
    let p = pulled.clone();
    let transport = limited(
        StatusCode::OK,
        move || Instrumented::body(1024, Some(10), false, &p),
        SMALL,
    );

    let body = as_layer_download(read(
        &transport,
        request(Method::GET, "/v2/x/blobs/sha256:a", false),
    ))
    .await
    .unwrap();

    assert_eq!(body.len(), 10 * 1024);
}

#[tokio::test]
async fn a_blob_path_outside_a_layer_download_is_limited() {
    let transport = limited(
        StatusCode::OK,
        || Instrumented::body(1024, Some(10), false, &Pulled::default()),
        SMALL,
    );

    let error = read(
        &transport,
        request(Method::GET, "/v2/x/blobs/sha256:a", false),
    )
    .await
    .unwrap_err();

    assert_too_large(&error, 1024);
}

#[tokio::test]
async fn a_token_request_is_limited_even_inside_a_layer_download() {
    let transport = limited(
        StatusCode::OK,
        || Instrumented::body(1024, Some(10), false, &Pulled::default()),
        SMALL,
    );

    let error = as_layer_download(read(&transport, request(Method::GET, "/token", true)))
        .await
        .unwrap_err();

    assert_too_large(&error, 1024);
}

#[tokio::test]
async fn only_a_get_is_a_layer_download() {
    let transport = limited(
        StatusCode::OK,
        || Instrumented::body(1024, Some(10), false, &Pulled::default()),
        SMALL,
    );

    for method in [Method::HEAD, Method::POST, Method::PUT, Method::PATCH] {
        let error = as_layer_download(read(
            &transport,
            request(method.clone(), "/v2/x/blobs/sha256:a", false),
        ))
        .await
        .unwrap_err();
        assert_too_large(&error, 1024);
    }
}

#[tokio::test]
async fn an_error_inside_a_layer_download_is_still_cut() {
    let pulled = Pulled::default();
    let p = pulled.clone();
    let transport = limited(
        StatusCode::SERVICE_UNAVAILABLE,
        move || Instrumented::body(100, None, false, &p),
        SMALL,
    );

    let body = as_layer_download(read(
        &transport,
        request(Method::GET, "/v2/x/blobs/sha256:a", false),
    ))
    .await
    .unwrap();

    assert_eq!(body.len(), 256);
}

#[tokio::test]
async fn futures_polled_together_keep_their_own_classification() {
    let transport = limited(
        StatusCode::OK,
        || Instrumented::body(512, Some(8), false, &Pulled::default()),
        SMALL,
    );
    let layer = || request(Method::GET, "/v2/x/blobs/sha256:a", false);

    // Both run on one task, interleaved, as `buffer_unordered` runs them.
    let (inside, outside, token, nested) = tokio::join!(
        as_layer_download(read(&transport, layer())),
        read(&transport, layer()),
        as_layer_download(read(&transport, request(Method::GET, "/token", true))),
        as_layer_download(as_layer_download(read(&transport, layer()))),
    );

    assert_eq!(inside.unwrap().len(), 4096);
    assert_too_large(&outside.unwrap_err(), 1024);
    assert_too_large(&token.unwrap_err(), 1024);
    assert_eq!(nested.unwrap().len(), 4096);
}

#[tokio::test]
async fn a_request_sent_from_a_spawned_task_does_not_inherit_the_layer_download() {
    let transport = limited(
        StatusCode::OK,
        || Instrumented::body(512, Some(8), false, &Pulled::default()),
        SMALL,
    );

    let spawned = as_layer_download(async {
        let transport = transport.clone();
        tokio::spawn(async move {
            read(
                &transport,
                request(Method::GET, "/v2/x/blobs/sha256:a", false),
            )
            .await
        })
        .await
        .unwrap()
    })
    .await;

    assert_too_large(&spawned.unwrap_err(), 1024);
}

#[tokio::test]
async fn errors_of_the_inner_body_pass_through_unchanged() {
    let transport = limited(
        StatusCode::OK,
        || {
            Body::wrap(http_body_util::StreamBody::new(futures::stream::iter([
                Ok(Frame::data(Bytes::from_static(b"abc"))),
                Err::<Frame<Bytes>, BoxError>(Box::new(std::io::Error::other("reset"))),
            ])))
        },
        SMALL,
    );

    let error = get(&transport).await.unwrap_err();

    assert!(error.downcast_ref::<std::io::Error>().is_some(), "{error}");
}

#[tokio::test]
async fn trailers_pass_through_and_are_not_counted() {
    let transport = limited(
        StatusCode::OK,
        || {
            let mut trailers = HeaderMap::new();
            trailers.insert("x-checksum", "1".parse().unwrap());
            Body::wrap(Instrumented {
                frame: Bytes::from(vec![b'x'; 1024]),
                frames: Some(1),
                declared: false,
                trailers: Some(trailers),
                pulled: Pulled::default(),
            })
        },
        SMALL,
    );

    let response = send(&transport, request(Method::GET, "/v2/", false)).await;
    let collected = response.into_body().collect().await.unwrap();

    assert_eq!(collected.trailers().unwrap()["x-checksum"], "1");
    assert_eq!(collected.to_bytes().len(), 1024);
}

#[tokio::test]
async fn dropping_a_body_mid_read_drops_the_connection() {
    let pulled = Pulled::default();
    let p = pulled.clone();
    let transport = limited(
        StatusCode::OK,
        move || Instrumented::body(10, None, false, &p),
        SMALL,
    );
    let mut body = send(&transport, request(Method::GET, "/v2/", false))
        .await
        .into_body();
    body.frame().await.unwrap().unwrap();
    assert!(!pulled.dropped());

    drop(body);

    assert!(pulled.dropped());
}

#[tokio::test]
async fn zero_and_maximal_limits_are_handled() {
    let zero = ResponseLimits {
        metadata: 0,
        error_body: 0,
    };
    let empty = limited(StatusCode::OK, Body::empty, zero);
    assert!(get(&empty).await.unwrap().is_empty());
    let one = limited(StatusCode::OK, || Body::from_bytes(vec![0u8; 1]), zero);
    assert_too_large(&get(&one).await.unwrap_err(), 0);
    let pulled = Pulled::default();
    let p = pulled.clone();
    let error = limited(
        StatusCode::BAD_GATEWAY,
        move || Instrumented::body(1, None, false, &p),
        zero,
    );
    assert!(get(&error).await.unwrap().is_empty());
    assert_eq!(pulled.frames(), 0);

    let max = ResponseLimits {
        metadata: u64::MAX,
        error_body: u64::MAX,
    };
    let large = limited(
        StatusCode::OK,
        || Instrumented::body(4096, Some(4), true, &Pulled::default()),
        max,
    );
    assert_eq!(get(&large).await.unwrap().len(), 4 * 4096);
}

#[test]
fn the_size_error_is_found_through_the_client_error() {
    let error =
        OciDistributionError::TransportError(Box::new(ResponseTooLarge::new(4 * 1024 * 1024)));

    assert_eq!(response_too_large(&error).unwrap().limit(), 4 * 1024 * 1024);
    assert_eq!(
        error.to_string(),
        "HTTP transport error: registry response is larger than the 4194304 byte limit"
    );
    let other = OciDistributionError::TransportError(Box::new(std::io::Error::other("reset")));
    assert!(response_too_large(&other).is_none());
    assert!(
        response_too_large(&OciDistributionError::ImageManifestNotFoundError(
            String::new()
        ))
        .is_none()
    );
}

// ---------------------------------------------------------------------------
// The client against a loopback registry.
// ---------------------------------------------------------------------------

/// How the stub server sends a response body.
#[derive(Clone)]
enum Payload {
    /// With a `Content-Length`.
    Sized(Vec<u8>),
    /// Chunked, in frames of 100 bytes.
    Chunked(Vec<u8>),
    /// No length; the body ends when the connection closes.
    UntilClose(Vec<u8>),
    /// Chunked frames of 16 KiB until the client goes away.
    Endless,
    /// Read the request and never answer.
    Stall,
    /// A `Content-Length` of this many bytes and no body, as for a `HEAD`.
    HeadOnly(usize),
}

#[derive(Clone)]
struct Reply {
    status: &'static str,
    headers: Vec<String>,
    payload: Payload,
}

impl Reply {
    fn new(status: &'static str, payload: Payload) -> Self {
        Self {
            status,
            headers: Vec::new(),
            payload,
        }
    }

    fn header(mut self, header: impl Into<String>) -> Self {
        self.headers.push(header.into());
        self
    }
}

type Route = Arc<dyn Fn(&str, &str) -> Reply + Send + Sync>;

/// A loopback HTTP/1.1 server. It records each request and how much of the
/// endless bodies it managed to send.
struct Server {
    address: String,
    requests: Arc<Mutex<Vec<String>>>,
    heads: Arc<Mutex<Vec<String>>>,
    endless_written: Arc<AtomicU64>,
    endless_closed: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start(route: impl Fn(&str, &str) -> Reply + Send + Sync + 'static) -> Self {
        Self::start_with(None, Arc::new(route)).await
    }

    async fn start_tls(
        acceptor: tokio_rustls::TlsAcceptor,
        route: impl Fn(&str, &str) -> Reply + Send + Sync + 'static,
    ) -> Self {
        Self::start_with(Some(acceptor), Arc::new(route)).await
    }

    async fn start_with(acceptor: Option<tokio_rustls::TlsAcceptor>, route: Route) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let endless_written = Arc::new(AtomicU64::new(0));
        let endless_closed = Arc::new(AtomicUsize::new(0));
        let state = (
            requests.clone(),
            heads.clone(),
            endless_written.clone(),
            endless_closed.clone(),
        );
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let route = route.clone();
                let state = state.clone();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    match acceptor {
                        Some(acceptor) => {
                            if let Ok(stream) = acceptor.accept(stream).await {
                                serve(stream, &*route, state).await;
                            }
                        }
                        None => serve(stream, &*route, state).await,
                    }
                });
            }
        });
        Self {
            address,
            requests,
            heads,
            endless_written,
            endless_closed,
            task,
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    fn count(&self, request: &str) -> usize {
        self.requests().iter().filter(|r| *r == request).count()
    }

    fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }

    /// Waits until the client has closed `n` endless bodies.
    async fn wait_endless_closed(&self, n: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.endless_closed.load(Ordering::SeqCst) < n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the client keeps reading an endless body");
        // Whatever was sent fits in the socket buffers, far below the body
        // a client without a limit would have kept reading.
        assert!(self.endless_written.load(Ordering::SeqCst) < 64 * 1024 * 1024);
    }
}

type ServerState = (
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<String>>>,
    Arc<AtomicU64>,
    Arc<AtomicUsize>,
);

async fn serve<S>(
    mut stream: S,
    route: &(dyn Fn(&str, &str) -> Reply + Send + Sync),
    state: ServerState,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (requests, heads, written, closed) = state;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let Ok(byte) = stream.read_u8().await else {
            return;
        };
        head.push(byte);
        assert!(head.len() < 16 * 1024);
    }
    let head = String::from_utf8(head).unwrap();
    let mut parts = head.split_whitespace();
    let method = parts.next().unwrap().to_string();
    let target = parts.next().unwrap().to_string();
    requests.lock().unwrap().push(format!("{method} {target}"));
    heads.lock().unwrap().push(head.clone());
    let reply = route(&method, &target);

    let mut response = format!("HTTP/1.1 {}\r\nConnection: close\r\n", reply.status);
    for header in &reply.headers {
        response.push_str(header);
        response.push_str("\r\n");
    }
    match &reply.payload {
        Payload::Sized(body) => {
            let _ = write!(response, "Content-Length: {}\r\n", body.len());
        }
        Payload::HeadOnly(length) => {
            let _ = write!(response, "Content-Length: {length}\r\n");
        }
        Payload::Chunked(_) | Payload::Endless => {
            response.push_str("Transfer-Encoding: chunked\r\n");
        }
        Payload::UntilClose(_) => {}
        Payload::Stall => {
            std::future::pending::<()>().await;
        }
    }
    response.push_str("\r\n");
    if stream.write_all(response.as_bytes()).await.is_err() {
        return;
    }
    let _ = match reply.payload {
        Payload::Sized(body) | Payload::UntilClose(body) => stream.write_all(&body).await,
        Payload::Chunked(body) => {
            for chunk in body.chunks(100) {
                let frame = [format!("{:x}\r\n", chunk.len()).as_bytes(), chunk, b"\r\n"].concat();
                if stream.write_all(&frame).await.is_err() {
                    return;
                }
            }
            stream.write_all(b"0\r\n\r\n").await
        }
        Payload::Endless => {
            let chunk = [b"4000\r\n".as_slice(), &[b'x'; 0x4000], b"\r\n"].concat();
            while stream.write_all(&chunk).await.is_ok() {
                written.fetch_add(0x4000, Ordering::SeqCst);
            }
            closed.fetch_add(1, Ordering::SeqCst);
            return;
        }
        Payload::HeadOnly(_) => Ok(()),
        Payload::Stall => unreachable!(),
    };
    let _ = stream.shutdown().await;
}

/// A placeholder proxy that no request reaches.
const UNUSED_PROXY: &str = "http://127.0.0.1:9";

/// A configuration for the loopback servers of these tests. An explicit proxy
/// stops reqwest from using the proxy environment variables, and `no_proxy`
/// sends loopback requests around it, so the servers are reached directly on
/// any machine. (`*` would not do: it matches host names, not addresses.)
fn config() -> ClientConfig {
    ClientConfig {
        protocol: ClientProtocol::Http,
        http_proxy: Some(UNUSED_PROXY.to_string()),
        https_proxy: Some(UNUSED_PROXY.to_string()),
        no_proxy: Some("127.0.0.0/8".to_string()),
        connect_timeout: Some(Duration::from_secs(5)),
        read_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    }
}

fn client() -> Client {
    bounded_client(config(), SMALL).unwrap()
}

fn reference(server: &Server) -> Reference {
    format!("{}/test/image:latest", server.address)
        .parse()
        .unwrap()
}

const MANIFEST_GET: &str = "GET /v2/test/image/manifests/latest";

fn manifest() -> Vec<u8> {
    let config = b"{}";
    serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": sha256(config),
            "size": config.len(),
        },
        "layers": [],
    }))
    .unwrap()
}

fn manifest_reply(payload: Payload) -> Reply {
    Reply::new("200 OK", payload).header("Content-Type: application/vnd.oci.image.manifest.v1+json")
}

fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

async fn pull_manifest(client: &Client, server: &Server) -> Result<(), OciDistributionError> {
    client
        .pull_image_manifest(&reference(server), &RegistryAuth::Anonymous)
        .await
        .map(drop)
}

fn assert_client_too_large(error: &OciDistributionError) {
    assert_eq!(
        response_too_large(error),
        Some(&ResponseTooLarge::new(1024)),
        "{error}"
    );
}

fn status_of(error: &OciDistributionError) -> Option<(u16, String)> {
    match error {
        OciDistributionError::ServerError { code, message, .. } => Some((*code, message.clone())),
        OciDistributionError::RegistryError { code, .. } => Some((*code, error.to_string())),
        OciDistributionError::AuthenticationFailure { status, reason } => {
            Some((*status, reason.clone()))
        }
        _ => None,
    }
}

#[tokio::test]
async fn a_manifest_within_the_limit_is_parsed() {
    let server = Server::start(|_, _| manifest_reply(Payload::Sized(manifest()))).await;

    let (manifest, _) = client()
        .pull_image_manifest(&reference(&server), &RegistryAuth::Anonymous)
        .await
        .unwrap();

    assert!(manifest.layers.is_empty());
}

#[tokio::test]
async fn a_head_response_is_not_judged_by_its_content_length() {
    // A HEAD response declares the length of a body it does not send.
    let digest = sha256(b"manifest");
    let header = format!("Docker-Content-Digest: {digest}");
    let server = Server::start(move |_, _| {
        manifest_reply(Payload::HeadOnly(1 << 20)).header(header.clone())
    })
    .await;

    let fetched = client()
        .fetch_manifest_digest(&reference(&server), &RegistryAuth::Anonymous)
        .await
        .unwrap();

    assert_eq!(fetched, digest);
    assert_eq!(server.requests(), ["HEAD /v2/test/image/manifests/latest"]);
}

#[tokio::test]
async fn an_oversized_manifest_fails_however_its_length_is_sent() {
    for payload in [
        Payload::Sized(vec![b' '; 1025]),
        Payload::Chunked(vec![b' '; 1025]),
        Payload::UntilClose(vec![b' '; 1025]),
    ] {
        let server = Server::start(move |_, _| manifest_reply(payload.clone())).await;

        let error = pull_manifest(&client(), &server).await.unwrap_err();

        assert_client_too_large(&error);
        assert_eq!(server.count(MANIFEST_GET), 1);
    }
}

#[tokio::test]
async fn an_endless_manifest_is_stopped_and_the_connection_closed() {
    let server = Server::start(|_, _| manifest_reply(Payload::Endless)).await;

    let error = pull_manifest(&client(), &server).await.unwrap_err();

    assert_client_too_large(&error);
    server.wait_endless_closed(1).await;
}

#[tokio::test]
async fn a_manifest_redirected_to_a_blob_path_is_still_limited() {
    let server = Server::start(|_, path| {
        if path.contains("/manifests/") {
            Reply::new("307 Temporary Redirect", Payload::Sized(Vec::new()))
                .header("Location: /v2/test/image/blobs/sha256:00")
        } else {
            manifest_reply(Payload::Sized(vec![b' '; 4096]))
        }
    })
    .await;

    let error = pull_manifest(&client(), &server).await.unwrap_err();

    assert_client_too_large(&error);
    assert_eq!(server.count("GET /v2/test/image/blobs/sha256:00"), 1);
}

/// A registry that asks for a Bearer token from its own `/token` endpoint,
/// which answers with `token`.
async fn token_registry(token: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Server {
    let port = Arc::new(Mutex::new(String::new()));
    let address = port.clone();
    let server = Server::start(move |_, path| {
        if path == "/v2/" {
            Reply::new("401 Unauthorized", Payload::Sized(Vec::new())).header(format!(
                "WWW-Authenticate: Bearer realm=\"http://{}/token\",service=\"stub\"",
                address.lock().unwrap()
            ))
        } else {
            token(path)
        }
    })
    .await;
    port.lock().unwrap().clone_from(&server.address);
    server
}

async fn authenticate(server: &Server) -> Result<(), OciDistributionError> {
    client()
        .auth(
            &reference(server),
            &RegistryAuth::Anonymous,
            RegistryOperation::Pull,
        )
        .await
        .map(drop)
}

#[tokio::test]
async fn an_oversized_token_response_fails() {
    for payload in [Payload::Sized(vec![b' '; 2048]), Payload::Endless] {
        let server = token_registry(move |_| {
            Reply::new("200 OK", payload.clone()).header("Content-Type: application/json")
        })
        .await;

        let error = authenticate(&server).await.unwrap_err();

        assert_client_too_large(&error);
        assert_eq!(
            server
                .requests()
                .iter()
                .filter(|r| r.starts_with("GET /token"))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn a_token_within_the_limit_is_accepted() {
    let server = token_registry(|_| {
        Reply::new("200 OK", Payload::Chunked(br#"{"token":"t"}"#.to_vec()))
            .header("Content-Type: application/json")
    })
    .await;

    authenticate(&server).await.unwrap();
}

#[tokio::test]
async fn an_oversized_authentication_failure_keeps_its_status() {
    let server = token_registry(|_| Reply::new("401 Unauthorized", Payload::Endless)).await;

    let error = authenticate(&server).await.unwrap_err();

    let (status, reason) = status_of(&error).expect("an authentication failure");
    assert!(
        matches!(error, OciDistributionError::AuthenticationFailure { .. }),
        "{error}"
    );
    assert_eq!(status, 401);
    assert_eq!(reason.len(), 256);
    server.wait_endless_closed(1).await;
}

#[tokio::test]
async fn a_token_service_redirect_is_not_followed() {
    let server = token_registry(|path| {
        if path.starts_with("/token") {
            Reply::new("302 Found", Payload::Sized(Vec::new())).header("Location: /elsewhere")
        } else {
            Reply::new("200 OK", Payload::Sized(br#"{"token":"t"}"#.to_vec()))
        }
    })
    .await;

    let error = authenticate(&server).await.unwrap_err();

    assert_eq!(status_of(&error).map(|(status, _)| status), Some(302));
    assert!(
        !server.requests().iter().any(|r| r.contains("/elsewhere")),
        "{:?}",
        server.requests()
    );
}

#[tokio::test]
async fn an_oversized_manifest_error_keeps_its_status() {
    for status in ["503 Service Unavailable", "404 Not Found"] {
        let server = Server::start(move |_, _| Reply::new(status, Payload::Endless)).await;

        let error = pull_manifest(&client(), &server).await.unwrap_err();

        let (code, message) = status_of(&error).expect("an error with a status");
        assert_eq!(code.to_string(), status[..3]);
        assert!(message.len() <= 512, "{message}");
        assert!(response_too_large(&error).is_none());
        server.wait_endless_closed(1).await;
    }
}

fn blob_registry(
    blob: Vec<u8>,
    blob_reply: impl Fn() -> Reply + Send + Sync + 'static,
) -> impl Fn(&str, &str) -> Reply + Send + Sync + 'static {
    let digest = sha256(&blob);
    move |_, path| {
        if path.starts_with("/storage/") {
            Reply::new("200 OK", Payload::Chunked(blob.clone()))
        } else if path.ends_with(&digest) {
            blob_reply()
        } else {
            Reply::new("404 Not Found", Payload::Sized(Vec::new()))
        }
    }
}

#[tokio::test]
async fn a_layer_larger_than_the_metadata_limit_is_downloaded() {
    let blob: Vec<u8> = (0..20_000u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let digest = sha256(&blob);
    for payload in [Payload::Sized(blob.clone()), Payload::Chunked(blob.clone())] {
        let server = Server::start(blob_registry(blob.clone(), move || {
            Reply::new("200 OK", payload.clone())
        }))
        .await;
        let mut out = Vec::new();

        pull_blob(&client(), &reference(&server), digest.as_str(), &mut out)
            .await
            .unwrap();

        assert_eq!(out, blob);
    }
}

#[tokio::test]
async fn a_layer_pulled_without_pull_blob_is_limited() {
    let blob = vec![7u8; 4096];
    let digest = sha256(&blob);
    let server = Server::start(blob_registry(blob.clone(), move || {
        Reply::new("200 OK", Payload::Sized(blob.clone()))
    }))
    .await;

    let error = client()
        .pull_blob(&reference(&server), digest.as_str(), Vec::new())
        .await
        .unwrap_err();

    assert_client_too_large(&error);
}

#[tokio::test]
async fn a_redirected_layer_is_followed_and_not_limited() {
    let blob = vec![9u8; 8192];
    let digest = sha256(&blob);
    let location = format!("Location: /storage/{digest}");
    let server = Server::start(blob_registry(blob.clone(), move || {
        Reply::new("307 Temporary Redirect", Payload::Sized(Vec::new())).header(location.clone())
    }))
    .await;
    let mut out = Vec::new();

    pull_blob(&client(), &reference(&server), digest.as_str(), &mut out)
        .await
        .unwrap();

    assert_eq!(out, blob);
    assert_eq!(server.count(&format!("GET /storage/{digest}")), 1);
}

#[tokio::test]
async fn an_endless_layer_error_keeps_its_status() {
    // GATOR-7bb99f66-01: the client stops reading at the limit and still
    // reports the 503, which callers retry.
    let digest = sha256(b"layer");
    let server = Server::start(blob_registry(b"layer".to_vec(), || {
        Reply::new("503 Service Unavailable", Payload::Endless)
    }))
    .await;

    let error = pull_blob(&client(), &reference(&server), digest.as_str(), Vec::new())
        .await
        .unwrap_err();

    let (code, message) = status_of(&error).expect("an error with a status");
    assert_eq!(code, 503);
    // The body was read from the registry itself, which shows that the
    // transport set the effective URL that `oci-client` compares.
    assert!(message.contains("xxxx"), "{message}");
    assert!(message.len() <= 512, "{message}");
    server.wait_endless_closed(1).await;
}

/// A registry that challenges the first request for the blob, so the client
/// fetches a token from `/token`, which answers with `token`, and then serves
/// the blob. `/v2/` needs no authentication.
async fn blob_behind_token(blob: Vec<u8>, token: Reply) -> Server {
    let address = Arc::new(Mutex::new(String::new()));
    let realm = address.clone();
    let digest = sha256(&blob);
    let blob_requests = AtomicUsize::new(0);
    let server = Server::start(move |_, path| {
        if path.starts_with("/token") {
            token.clone()
        } else if path == "/v2/" {
            Reply::new("200 OK", Payload::Sized(Vec::new()))
        } else if !path.ends_with(&digest) {
            Reply::new("404 Not Found", Payload::Sized(Vec::new()))
        } else if blob_requests.fetch_add(1, Ordering::SeqCst) == 0 {
            Reply::new("401 Unauthorized", Payload::Sized(Vec::new())).header(format!(
                "WWW-Authenticate: Bearer realm=\"http://{}/token\",service=\"stub\"",
                realm.lock().unwrap()
            ))
        } else {
            Reply::new("200 OK", Payload::Sized(blob.clone()))
        }
    })
    .await;
    address.lock().unwrap().clone_from(&server.address);
    server
}

#[tokio::test]
async fn a_token_fetched_during_a_layer_download_is_limited() {
    // The layer is larger than the limit, so only the layer download exempts it.
    let blob = vec![3u8; 8192];
    let digest = sha256(&blob);
    let blob_get = format!("GET /v2/test/image/blobs/{digest}");
    for (token, fits) in [
        (Payload::Chunked(br#"{"token":"t"}"#.to_vec()), true),
        (Payload::Sized(vec![b' '; 2048]), false),
        (Payload::Endless, false),
    ] {
        let reply = Reply::new("200 OK", token).header("Content-Type: application/json");
        let server = blob_behind_token(blob.clone(), reply).await;
        let client = client();
        // As the driver does: store the credentials, so that the layer request
        // answers the registry's challenge.
        client
            .auth(
                &reference(&server),
                &RegistryAuth::Anonymous,
                RegistryOperation::Pull,
            )
            .await
            .unwrap();
        let mut out = Vec::new();

        let result = pull_blob(&client, &reference(&server), digest.as_str(), &mut out).await;

        let token_requests = server
            .requests()
            .iter()
            .filter(|request| request.starts_with("GET /token"))
            .count();
        assert_eq!(token_requests, 1, "{:?}", server.requests());
        if fits {
            result.unwrap();
            assert_eq!(out, blob);
            assert_eq!(server.count(&blob_get), 2);
        } else {
            assert_client_too_large(&result.unwrap_err());
            assert!(out.is_empty());
            assert_eq!(server.count(&blob_get), 1);
        }
    }
}

#[test]
fn every_client_config_field_is_reviewed_for_transport_parity() {
    // `bounded_client` builds the transport that `oci-client` builds from its
    // configuration. This pattern names every field, so a field added by an
    // `oci-client` upgrade stops the build here: decide whether
    // `client_builder` must apply it, then add it below.
    let ClientConfig {
        // Applied by `client_builder`, as `oci-client` 0.19.0 applies them.
        accept_invalid_certificates: _,
        tls_certs_only: _,
        extra_root_certificates: _,
        read_timeout: _,
        connect_timeout: _,
        user_agent: _,
        https_proxy: _,
        http_proxy: _,
        no_proxy: _,
        // Read by the client itself, not by its transport.
        protocol: _,
        trusted_token_origins: _,
        use_monolithic_push: _,
        platform_resolver: _,
        max_concurrent_upload: _,
        max_concurrent_download: _,
        max_listing_pages: _,
        default_token_expiration_secs: _,
    } = ClientConfig::default();
}

#[tokio::test]
async fn the_transport_follows_redirects_unless_told_not_to() {
    let server = Server::start(|_, path| match path {
        "/hop" => Reply::new("307 Temporary Redirect", Payload::Sized(Vec::new()))
            .header("Location: /target"),
        _ => Reply::new("200 OK", Payload::Sized(b"done".to_vec())),
    })
    .await;
    let transport = reqwest_transport(&config()).unwrap();
    let hop = || {
        http::Request::get(format!("http://{}/hop", server.address))
            .body(Body::empty())
            .unwrap()
    };

    let followed = send(&transport, hop()).await;
    let mut held = hop();
    held.extensions_mut().insert(NoRedirect);
    let not_followed = send(&transport, held).await;

    assert_eq!(followed.status(), StatusCode::OK);
    assert_eq!(
        followed
            .extensions()
            .get::<EffectiveUrl>()
            .unwrap()
            .0
            .path(),
        "/target"
    );
    assert_eq!(not_followed.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        not_followed
            .extensions()
            .get::<EffectiveUrl>()
            .unwrap()
            .0
            .path(),
        "/hop"
    );
}

#[tokio::test]
async fn the_configured_proxy_and_no_proxy_are_used() {
    let proxy =
        Server::start(|_, _| Reply::new("200 OK", Payload::Sized(b"proxied".to_vec()))).await;
    let direct =
        Server::start(|_, _| Reply::new("200 OK", Payload::Sized(b"direct".to_vec()))).await;
    let transport = |no_proxy: Option<&str>| {
        reqwest_transport(&ClientConfig {
            http_proxy: Some(format!("http://{}", proxy.address)),
            no_proxy: no_proxy.map(str::to_string),
            ..config()
        })
        .unwrap()
    };
    let get = |url: String| http::Request::get(url).body(Body::empty()).unwrap();

    let via_proxy = read(&transport(None), get("http://registry.invalid/v2/".into()))
        .await
        .unwrap();
    let bypassed = read(
        &transport(Some("127.0.0.1")),
        get(format!("http://{}/v2/", direct.address)),
    )
    .await
    .unwrap();

    assert_eq!(via_proxy, "proxied");
    assert_eq!(proxy.requests(), ["GET http://registry.invalid/v2/"]);
    assert_eq!(bypassed, "direct");
    assert_eq!(direct.requests(), ["GET /v2/"]);
}

#[tokio::test]
async fn the_read_timeout_and_user_agent_are_applied() {
    let server = Server::start(|_, _| Reply::new("200 OK", Payload::Stall)).await;
    let client = bounded_client(
        ClientConfig {
            read_timeout: Some(Duration::from_millis(200)),
            user_agent: "openshell-test/1",
            ..config()
        },
        SMALL,
    )
    .unwrap();

    let error = tokio::time::timeout(Duration::from_secs(10), pull_manifest(&client, &server))
        .await
        .expect("the read timeout applies")
        .unwrap_err();

    assert!(
        matches!(&error, OciDistributionError::RequestError(e) if e.is_timeout()),
        "{error:?}"
    );
    assert!(
        server.heads()[0]
            .to_ascii_lowercase()
            .contains("user-agent: openshell-test/1"),
        "{:?}",
        server.heads()
    );
}

/// A TLS acceptor with a fresh self-signed certificate for 127.0.0.1, and that
/// certificate in PEM.
fn tls() -> (tokio_rustls::TlsAcceptor, Certificate) {
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![certified.cert.der().clone()], key)
    .unwrap();
    let pem = Certificate {
        encoding: CertificateEncoding::Pem,
        data: certified.cert.pem().into_bytes(),
    };
    (tokio_rustls::TlsAcceptor::from(Arc::new(server)), pem)
}

#[tokio::test]
async fn the_certificate_options_are_applied() {
    let (acceptor, certificate) = tls();
    let server =
        Server::start_tls(acceptor, |_, _| manifest_reply(Payload::Sized(manifest()))).await;
    let https = |config: ClientConfig| {
        bounded_client(
            ClientConfig {
                protocol: ClientProtocol::Https,
                ..config
            },
            SMALL,
        )
        .unwrap()
    };

    let untrusted = pull_manifest(&https(config()), &server).await;
    let only = pull_manifest(
        &https(ClientConfig {
            tls_certs_only: vec![certificate.clone()],
            ..config()
        }),
        &server,
    )
    .await;
    let extra = pull_manifest(
        &https(ClientConfig {
            extra_root_certificates: vec![certificate],
            ..config()
        }),
        &server,
    )
    .await;
    let insecure = pull_manifest(
        &https(ClientConfig {
            accept_invalid_certificates: true,
            ..config()
        }),
        &server,
    )
    .await;

    assert!(
        matches!(&untrusted, Err(OciDistributionError::RequestError(e)) if e.is_connect()),
        "{untrusted:?}"
    );
    only.unwrap();
    extra.unwrap();
    insecure.unwrap();
}

#[test]
fn a_configuration_that_cannot_be_built_is_an_error() {
    let result = bounded_client(
        ClientConfig {
            https_proxy: Some("not a proxy url".to_string()),
            ..config()
        },
        SMALL,
    );

    assert!(result.is_err());
}
