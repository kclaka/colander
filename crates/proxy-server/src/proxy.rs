use crate::cache_layer::{CacheLayer, HttpLookup};
use crate::freshness::Freshness;
use arc_swap::ArcSwap;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use bytes::{Bytes, BytesMut};
use colander_cache::traits::CachedResponse;
use futures_util::{stream, StreamExt};
use http_body_util::{BodyExt, BodyStream, StreamBody};
use hyper::body::{Body as _, Frame};
use hyper_util::client::legacy::Client;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::time::{timeout_at, Instant as TokioInstant};

pub type HttpClient = Client<hyper_util::client::legacy::connect::HttpConnector, Body>;

pub struct AppState {
    pub cache: ArcSwap<CacheLayer>,
    pub client: HttpClient,
    pub upstream_url: String,
}

/// Timeout is a handler extension so all protocols can share the same AppState.
#[derive(Clone, Copy)]
pub struct UpstreamTimeout(pub Duration);

pub async fn proxy_handler(
    State(state): State<Arc<AppState>>,
    axum::Extension(UpstreamTimeout(timeout)): axum::Extension<UpstreamTimeout>,
    req: Request<Body>,
) -> Response<Body> {
    let deadline = TokioInstant::now() + timeout;
    let cache = state.cache.load_full();
    let (mut parts, body) = req.into_parts();
    let invalidates = !matches!(
        parts.method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    );
    let cacheable_request =
        body.is_end_stream() && request_is_cacheable(&parts.method, &parts.headers);
    let cache_key = format!(
        "GET:{}:{}",
        parts
            .headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        parts.uri
    );
    let pending_fill = if cacheable_request {
        match timeout_at(deadline, cache.lookup_http(&cache_key)).await {
            Ok(HttpLookup::Hit(cached)) => return cached_response(&cache, &cached),
            Ok(HttpLookup::Miss(fill)) => Some(fill),
            Err(_) => return gateway_error(StatusCode::GATEWAY_TIMEOUT),
        }
    } else {
        None
    };

    let upstream_uri = format!(
        "{}{}",
        state.upstream_url.trim_end_matches('/'),
        parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/")
    );
    parts.uri = match upstream_uri.parse() {
        Ok(uri) => uri,
        Err(_) => return gateway_error(StatusCode::BAD_GATEWAY),
    };
    strip_hop_by_hop(&mut parts.headers);
    // Hyper fills Host from the upstream authority instead of the client's host.
    parts.headers.remove("host");
    let sent_at = Instant::now();
    let upstream = match timeout_at(
        deadline,
        state.client.request(Request::from_parts(parts, body)),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            tracing::warn!(%error, "upstream request failed");
            return gateway_error(StatusCode::BAD_GATEWAY);
        }
        Err(_) => return gateway_error(StatusCode::GATEWAY_TIMEOUT),
    };
    let received_at = Instant::now();
    let received_wall = SystemTime::now();
    let (mut parts, mut body) = upstream.into_parts();
    if invalidates && parts.status.as_u16() < 400 {
        state.cache.load().invalidate_http(&cache_key);
    }
    let freshness = if pending_fill.is_some() && parts.status == StatusCode::OK {
        Freshness::from_headers(
            &parts.headers,
            cache.default_ttl(),
            received_wall,
            received_at,
            received_at - sent_at,
        )
    } else {
        None
    };
    strip_hop_by_hop(&mut parts.headers);
    let known_large = parts
        .headers
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|size| size > cache.max_body_size as u64);

    let pending_fill = pending_fill.and_then(|fill| match freshness {
        Some(freshness) if !known_large => Some((fill, freshness)),
        _ => {
            fill.skip_storage();
            None
        }
    });
    let mut buffered = BytesMut::new();
    if let Some((fill, freshness)) = pending_fill {
        loop {
            match timeout_at(deadline, body.frame()).await {
                Ok(Some(Ok(frame))) => {
                    match frame.into_data() {
                        Ok(data) => buffered.extend_from_slice(&data),
                        Err(trailers) => {
                            // Preserve trailers, but don't store responses that have them.
                            fill.skip_storage();
                            let prefix = stream::iter(vec![
                                Ok(Frame::data(buffered.freeze())),
                                Ok(trailers),
                            ]);
                            let mut response = Response::from_parts(
                                parts,
                                timed_body(prefix.chain(BodyStream::new(body)), deadline),
                            );
                            add_cache_headers(&mut response, &cache, "MISS");
                            return response;
                        }
                    }
                    if buffered.len() > cache.max_body_size {
                        break;
                    }
                }
                Ok(Some(Err(_))) => return gateway_error(StatusCode::BAD_GATEWAY),
                Err(_) => return gateway_error(StatusCode::GATEWAY_TIMEOUT),
                Ok(None) => {
                    let bytes = buffered.freeze();
                    if let Some(entry) = freshness.into_entry(&parts, bytes.clone()) {
                        fill.store(entry);
                    } else {
                        fill.skip_storage();
                    }
                    let mut response = Response::from_parts(parts, Body::from(bytes));
                    add_cache_headers(&mut response, &cache, "MISS");
                    return response;
                }
            }
        }
        fill.skip_storage();
    }
    // Non-cacheable and oversized responses are streamed with bounded buffering.
    let prefix = stream::iter(if buffered.is_empty() {
        vec![]
    } else {
        vec![Ok(Frame::data(buffered.freeze()))]
    });
    let mut response = Response::from_parts(
        parts,
        timed_body(prefix.chain(BodyStream::new(body)), deadline),
    );
    add_cache_headers(&mut response, &cache, "MISS");
    response
}

fn cached_response(cache: &CacheLayer, cached: &CachedResponse) -> Response<Body> {
    let mut response = Response::builder().status(cached.status);
    for (key, value) in &cached.headers {
        response = response.header(key.as_str(), value.as_str());
    }
    let mut response = response.body(Body::from(cached.body.clone())).unwrap();
    let age = response
        .headers()
        .get("age")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_add(cached.inserted_at.elapsed().as_secs());
    response
        .headers_mut()
        .insert("age", HeaderValue::from_str(&age.to_string()).unwrap());
    add_cache_headers(&mut response, cache, "HIT");
    response
}

fn timed_body<S>(frames: S, deadline: TokioInstant) -> Body
where
    S: futures_util::Stream<Item = Result<Frame<Bytes>, hyper::Error>> + Send + 'static,
{
    let frames = Box::pin(frames);
    Body::new(StreamBody::new(stream::unfold(
        Some(frames),
        move |state| async move {
            let mut frames = state?;
            match timeout_at(deadline, frames.next()).await {
                Ok(Some(Ok(frame))) => Some((Ok(frame), Some(frames))),
                Ok(Some(Err(error))) => Some((Err(std::io::Error::other(error)), None)),
                Ok(None) => None,
                Err(_) => Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "upstream body timed out",
                    )),
                    None,
                )),
            }
        },
    )))
}

fn add_cache_headers(response: &mut Response<Body>, cache: &CacheLayer, status: &'static str) {
    let headers = response.headers_mut();
    headers.insert("x-cache", HeaderValue::from_static(status));
    headers.insert(
        "x-cache-policy",
        HeaderValue::from_static(cache.primary_name()),
    );
    headers.insert(
        "x-mode",
        HeaderValue::from_static(if cache.is_demo_mode() {
            "demo"
        } else {
            "bench"
        }),
    );
}

fn gateway_error(status: StatusCode) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(Body::from(
            status.canonical_reason().unwrap_or("Upstream error"),
        ))
        .unwrap()
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let nominated: Vec<String> = headers
        .get_all("connection")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(|name| name.trim().to_owned()))
        .collect();
    for name in nominated {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "proxy-connection",
    ] {
        headers.remove(name);
    }
}

fn request_is_cacheable(method: &Method, headers: &HeaderMap) -> bool {
    method == Method::GET
        && headers
            .get("content-length")
            .is_none_or(|value| value == "0")
        && !headers.keys().any(|name| {
            matches!(
                name.as_str(),
                "authorization"
                    | "cookie"
                    | "range"
                    | "cache-control"
                    | "pragma"
                    | "transfer-encoding"
            ) || name.as_str().starts_with("if-")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::any, Router};
    use hyper_util::rt::TokioExecutor;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;

    async fn origin(req: Request<Body>) -> Response<Body> {
        let path = req.uri().path().to_owned();
        if path == "/slow" {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if path == "/echo" {
            assert!(!req.headers().contains_key("x-hop"));
            assert_ne!(req.headers().get("host").unwrap(), "client.example");
            let auth = req.headers().get("authorization").unwrap().clone();
            let content_type = req.headers().get("content-type").unwrap().clone();
            let bytes = req.into_body().collect().await.unwrap().to_bytes();
            return Response::builder()
                .header("x-auth", auth)
                .header("content-type", content_type)
                .body(Body::from(bytes))
                .unwrap();
        }
        let mut response = Response::builder().header("cache-control", "public, max-age=60");
        match path.as_str() {
            "/private" => response = response.header("set-cookie", "session=secret"),
            "/vary" => {
                response = response.header("vary", "Accept-Language");
                if let Some(language) = req.headers().get("accept-language") {
                    response = response.header("content-language", language);
                }
            }
            "/multiple" => response = response.header("cache-control", "private=\"X-Secret\""),
            "/age" => response = response.header("age", "120"),
            "/expired" => {
                response = Response::builder().header("expires", "Sun, 06 Nov 1994 08:49:37 GMT")
            }
            "/expires-zero" => response = Response::builder().header("expires", "0"),
            "/expires-future" => {
                let future = SystemTime::now() + Duration::from_secs(60);
                response = Response::builder().header("expires", httpdate::fmt_http_date(future));
            }
            "/max-age-wins" => response = response.header("expires", "0"),
            "/quoted-note" => {
                response = response.header("cache-control", r#"note="first, no-cache, last""#);
            }
            "/quoted-age" => {
                response = Response::builder()
                    .header("cache-control", r#"note="first, max-age=60, last""#)
                    .header("expires", "0");
            }
            "/older-origin" => {
                let date = SystemTime::now() - Duration::from_secs(15);
                response = response.header("date", httpdate::fmt_http_date(date));
            }
            "/hop" => {
                response = response
                    .header("connection", "x-hop")
                    .header("x-hop", "remove me")
            }
            "/body-timeout" | "/stream-timeout" => {
                if path == "/stream-timeout" {
                    response = response.header("cache-control", "no-store");
                }
                return response
                    .body(Body::from_stream(stream::once(async {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        Ok::<_, std::io::Error>(Bytes::from_static(b"body"))
                    })))
                    .unwrap();
            }
            "/large" => {
                return response
                    .body(Body::from_stream(stream::iter([
                        Ok::<_, std::io::Error>(Bytes::from_static(b"1234")),
                        Ok(Bytes::from_static(b"5678")),
                        Ok(Bytes::from_static(b"90")),
                    ])))
                    .unwrap()
            }
            _ => {}
        }
        response.body(Body::from("body")).unwrap()
    }

    async fn setup() -> (Arc<AppState>, tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let router = Router::new().fallback(any(move |request: Request<Body>| {
            observed.fetch_add(1, Ordering::Relaxed);
            origin(request)
        }));
        let (state, server) = serve_origin(router).await;
        (state, server, calls)
    }

    async fn serve_origin(router: Router) -> (Arc<AppState>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let state = Arc::new(AppState {
            cache: ArcSwap::from(Arc::new(CacheLayer::new(
                "sieve",
                Some("lru"),
                1024,
                Duration::from_secs(60),
                4,
            ))),
            client: Client::builder(TokioExecutor::new()).build_http(),
            upstream_url: format!("http://{address}"),
        });
        (state, server)
    }

    async fn request(state: &Arc<AppState>, req: Request<Body>) -> Response<Body> {
        proxy_handler(
            State(state.clone()),
            axum::Extension(UpstreamTimeout(Duration::from_secs(2))),
            req,
        )
        .await
    }

    fn get(path: &str) -> Request<Body> {
        Request::builder().uri(path).body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn forwards_headers_and_body_without_hop_headers() {
        let (state, server, _) = setup().await;
        let response = request(
            &state,
            Request::builder()
                .method("POST")
                .uri("/echo")
                .header("host", "client.example")
                .header("authorization", "Bearer token")
                .header("content-type", "application/json")
                .header("connection", "x-hop")
                .header("x-hop", "secret")
                .body(Body::from("{\"ok\":true}"))
                .unwrap(),
        )
        .await;
        assert_eq!(response.headers()["x-auth"], "Bearer token");
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "{\"ok\":true}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn cache_hits_preserve_body_but_never_replay_hop_headers() {
        let (state, server, calls) = setup().await;
        for expected in ["MISS", "HIT"] {
            let response = request(&state, get("/hop")).await;
            assert_eq!(response.headers()["x-cache"], expected);
            assert!(!response.headers().contains_key("x-hop"));
            assert!(!response.headers().contains_key("connection"));
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                "body"
            );
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn personalized_conditional_and_cache_directive_requests_bypass_hits() {
        let (state, server, _) = setup().await;
        request(&state, get("/public")).await;
        for (header, value) in [
            ("authorization", "Bearer secret"),
            ("cookie", "session=1"),
            ("range", "bytes=0-1"),
            ("if-none-match", "etag"),
            ("cache-control", "no-cache"),
            ("pragma", "no-cache"),
        ] {
            let req = Request::builder()
                .uri("/public")
                .header(header, value)
                .body(Body::empty())
                .unwrap();
            assert_eq!(request(&state, req).await.headers()["x-cache"], "MISS");
        }
        for path in ["/private", "/vary", "/multiple", "/age"] {
            for _ in 0..2 {
                assert_eq!(
                    request(&state, get(path)).await.headers()["x-cache"],
                    "MISS",
                    "{path}"
                );
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn origin_expiration_controls_reuse() {
        let (state, server, calls) = setup().await;
        for (path, second) in [
            ("/expired", "MISS"),
            ("/expires-zero", "MISS"),
            ("/expires-future", "HIT"),
            ("/max-age-wins", "HIT"),
        ] {
            assert_get(request(&state, get(path)).await, "MISS", "body").await;
            let response = request(&state, get(path)).await;
            assert_eq!(response.headers()["x-cache"], second, "{path}");
        }
        assert_eq!(calls.load(Ordering::Relaxed), 6);
        server.abort();
    }

    #[tokio::test]
    async fn quoted_extension_values_do_not_change_origin_cache_policy() {
        let (state, server, calls) = setup().await;
        for path in ["/quoted-note", "/quoted-age"] {
            assert_get(request(&state, get(path)).await, "MISS", "body").await;
        }
        let cacheable = request(&state, get("/quoted-note")).await;
        let expired = request(&state, get("/quoted-age")).await;
        assert_eq!(
            [
                &cacheable.headers()["x-cache"],
                &expired.headers()["x-cache"]
            ],
            ["HIT", "MISS"],
        );
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        server.abort();
    }

    #[tokio::test]
    async fn hit_age_includes_time_since_the_origin_date() {
        let (state, server, _) = setup().await;
        assert_get(request(&state, get("/older-origin")).await, "MISS", "body").await;
        let hit = request(&state, get("/older-origin")).await;
        assert_eq!(hit.headers()["x-cache"], "HIT");
        assert!(
            hit.headers()["age"]
                .to_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                >= 15
        );
        server.abort();
    }

    #[tokio::test]
    async fn successful_mutations_invalidate_cached_get_responses() {
        let (state, server, _) = setup().await;
        request(&state, get("/resource")).await;
        assert_eq!(
            request(&state, get("/resource")).await.headers()["x-cache"],
            "HIT"
        );
        request(
            &state,
            Request::builder()
                .method("PUT")
                .uri("/resource")
                .body(Body::from("new"))
                .unwrap(),
        )
        .await;
        assert_eq!(
            request(&state, get("/resource")).await.headers()["x-cache"],
            "MISS"
        );
        server.abort();
    }

    // Pause the first matching request after reading the resource. A PUT commits
    // its update just before returning to the proxy.
    fn pausable_origin(method: Method) -> (Router, Arc<Notify>, Arc<Notify>) {
        let started = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let updated = Arc::new(AtomicBool::new(false));
        let pause_next = Arc::new(AtomicBool::new(true));
        let router = Router::new().fallback(any({
            let started = started.clone();
            let resume = resume.clone();
            move |req: Request<Body>| {
                let pause = req.method() == method && pause_next.swap(false, Ordering::SeqCst);
                let write = req.method() == Method::PUT;
                let updated = updated.clone();
                let started = started.clone();
                let resume = resume.clone();
                async move {
                    let body = if updated.load(Ordering::SeqCst) {
                        "new"
                    } else {
                        "old"
                    };
                    if pause {
                        started.notify_one();
                        resume.notified().await;
                    }
                    if write {
                        updated.store(true, Ordering::SeqCst);
                    }
                    body
                }
            }
        }));
        (router, started, resume)
    }

    fn put() -> Request<Body> {
        Request::put("/resource").body(Body::empty()).unwrap()
    }

    async fn assert_get(response: Response<Body>, cache_status: &str, body: &str) {
        assert_eq!(response.headers()["x-cache"], cache_status);
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
    }

    #[derive(Default)]
    struct OriginGate {
        calls: AtomicUsize,
        started: Notify,
        resume: Notify,
    }

    async fn hold_first_response() -> (Arc<AppState>, tokio::task::JoinHandle<()>, Arc<OriginGate>)
    {
        let gate = Arc::new(OriginGate::default());
        let router = Router::new().fallback(any({
            let gate = gate.clone();
            move |req: Request<Body>| {
                let gate = gate.clone();
                async move {
                    let first = gate.calls.fetch_add(1, Ordering::SeqCst) == 0;
                    let response = origin(req).await;
                    if first {
                        gate.started.notify_one();
                        gate.resume.notified().await;
                    }
                    response
                }
            }
        }));
        let (state, server) = serve_origin(router).await;
        (state, server, gate)
    }

    async fn start_held_get(
        state: &Arc<AppState>,
        gate: &OriginGate,
        req: Request<Body>,
    ) -> tokio::task::JoinHandle<Response<Body>> {
        let state = state.clone();
        let first = tokio::spawn(async move { request(&state, req).await });
        tokio::time::timeout(Duration::from_secs(2), gate.started.notified())
            .await
            .unwrap();
        first
    }

    #[tokio::test]
    async fn coalesces_a_cold_burst_into_one_origin_fetch() {
        let (state, server, gate) = hold_first_response().await;
        let first = start_held_get(&state, &gate, get("/item")).await;
        let mut readers = std::pin::pin!(futures_util::future::join_all(
            (0..8).map(|_| request(&state, get("/item")))
        ));
        assert!(futures_util::poll!(&mut readers).is_pending());
        gate.resume.notify_one();
        assert_get(first.await.unwrap(), "MISS", "body").await;
        for response in readers.await {
            assert_get(response, "HIT", "body").await;
        }
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
        let cache = state.cache.load();
        for stats in [cache.primary_stats(), cache.comparison_stats().unwrap()] {
            assert_eq!((stats.hits, stats.misses), (8, 1));
        }
        server.abort();
    }

    #[tokio::test]
    async fn vary_releases_waiters_to_fetch_their_own_representations() {
        let (state, server, gate) = hold_first_response().await;
        let language = |lang| {
            Request::get("/vary")
                .header("accept-language", lang)
                .body(Body::empty())
                .unwrap()
        };
        let first = start_held_get(&state, &gate, language("en")).await;
        let mut second = std::pin::pin!(request(&state, language("fr")));
        assert!(futures_util::poll!(&mut second).is_pending());
        gate.resume.notify_one();
        assert_eq!(first.await.unwrap().headers()["content-language"], "en");
        let response = second.await;
        assert_eq!(response.headers()["content-language"], "fr");
        assert_get(response, "MISS", "body").await;
        assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.cache.load().primary_stats().current_size, 0);
        server.abort();
    }

    #[tokio::test]
    async fn a_waiter_keeps_its_deadline_and_personalized_requests_bypass_the_fill() {
        let (state, server, gate) = hold_first_response().await;
        let first = start_held_get(&state, &gate, get("/item")).await;
        let waiting = proxy_handler(
            State(state.clone()),
            axum::Extension(UpstreamTimeout(Duration::from_millis(20))),
            get("/item"),
        )
        .await;
        assert_eq!(waiting.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);

        let private = Request::get("/item")
            .header("cookie", "locale=en")
            .body(Body::empty())
            .unwrap();
        assert_get(request(&state, private).await, "MISS", "body").await;
        gate.resume.notify_one();
        assert_get(first.await.unwrap(), "MISS", "body").await;
        assert_get(request(&state, get("/item")).await, "HIT", "body").await;
        assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn older_get_cannot_overwrite_the_fill_after_a_successful_write() {
        let (router, started, resume) = pausable_origin(Method::GET);
        let (state, server) = serve_origin(router).await;
        let reader = state.clone();
        let old = tokio::spawn(async move { request(&reader, get("/resource")).await });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();

        let mut waiter = std::pin::pin!(request(&state, get("/resource")));
        assert!(futures_util::poll!(&mut waiter).is_pending());
        assert_eq!(request(&state, put()).await.status(), StatusCode::OK);
        assert_get(waiter.await, "MISS", "new").await;
        resume.notify_one();
        assert_get(old.await.unwrap(), "MISS", "old").await;
        assert_get(request(&state, get("/resource")).await, "HIT", "new").await;
        server.abort();
    }

    #[tokio::test]
    async fn a_write_invalidates_the_cache_active_when_the_origin_commits() {
        let (router, started, resume) = pausable_origin(Method::PUT);
        let (state, server) = serve_origin(router).await;
        let writer = state.clone();
        let update = tokio::spawn(async move { request(&writer, put()).await });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();

        state.cache.store(Arc::new(CacheLayer::new(
            "fifo",
            None,
            64,
            Duration::from_secs(60),
            4,
        )));
        assert_get(request(&state, get("/resource")).await, "MISS", "old").await;
        resume.notify_one();
        assert_eq!(update.await.unwrap().status(), StatusCode::OK);
        assert_get(request(&state, get("/resource")).await, "MISS", "new").await;
        server.abort();
    }

    #[tokio::test]
    async fn streams_oversized_chunked_responses_without_truncation_or_caching() {
        let (state, server, _) = setup().await;
        for _ in 0..2 {
            let response = request(&state, get("/large")).await;
            assert_eq!(response.headers()["x-cache"], "MISS");
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                "1234567890"
            );
        }
        assert_eq!(state.cache.load().primary_stats().current_size, 0);
        server.abort();
    }

    #[tokio::test]
    async fn timeouts_cover_headers_buffered_bodies_and_streamed_bodies() {
        let (state, server, _) = setup().await;
        for path in ["/slow", "/body-timeout", "/stream-timeout"] {
            let response = proxy_handler(
                State(state.clone()),
                axum::Extension(UpstreamTimeout(Duration::from_millis(20))),
                get(path),
            )
            .await;
            if path == "/stream-timeout" {
                assert!(response.into_body().collect().await.is_err());
            } else {
                assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
            }
        }
        server.abort();
    }
}
