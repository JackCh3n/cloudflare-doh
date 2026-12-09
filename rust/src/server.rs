use std::{
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::State,
    http::{header, Method, Request, StatusCode},
    response::Response,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use bytes::Bytes;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use crate::{
    cache::{CacheEntry, DnsCache},
    config::Config,
    dns,
    upstream::{header_value, is_do_h_request, Upstream},
};

pub const MAX_BODY_BYTES: usize = 64 * 1024;
const CAMOUFLAGE: &str = include_str!("../../index.html");
const RESPONSE_HOP_HEADERS: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

struct RateWindow {
    start: Instant,
    count: u64,
}

impl Default for RateWindow {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            count: 0,
        }
    }
}

pub struct AppState {
    pub config: Config,
    pub upstream: Upstream,
    pub cache: Option<DnsCache>,
    in_flight: Semaphore,
    in_flight_num: AtomicUsize,
    total_requests: AtomicU64,
    upstream_errors: AtomicU64,
    started_at: Instant,
    rate: Mutex<RateWindow>,
}

impl AppState {
    pub fn new(config: Config) -> anyhow::Result<Arc<Self>> {
        let upstream = Upstream::new(&config)?;
        let cache = (config.cache_max_ttl > 0)
            .then(|| DnsCache::new(config.cache_entries.max(1), 64 * 1024 * 1024));
        Ok(Arc::new(Self {
            in_flight: Semaphore::new(config.max_in_flight.max(1)),
            config,
            upstream,
            cache,
            in_flight_num: AtomicUsize::new(0),
            total_requests: AtomicU64::new(0),
            upstream_errors: AtomicU64::new(0),
            started_at: Instant::now(),
            rate: Mutex::new(RateWindow {
                start: Instant::now(),
                count: 0,
            }),
        }))
    }

    fn too_many_requests(&self) -> bool {
        if self.config.max_rps == 0 {
            return false;
        }
        let mut rate = self.rate.lock();
        if rate.start.elapsed() >= Duration::from_secs(1) {
            rate.start = Instant::now();
            rate.count = 0;
        }
        rate.count += 1;
        rate.count > self.config.max_rps as u64
    }
}

async fn node_header(
    State(state): State<Arc<AppState>>,
    request: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    let mut response = next.run(request).await;
    if !state.config.node_name.is_empty() {
        if let Ok(value) = axum::http::HeaderValue::from_str(&state.config.node_name) {
            response.headers_mut().insert("x-node", value);
        }
    }
    response
}

pub fn router(state: Arc<AppState>) -> axum::Router {
    axum::Router::new()
        .fallback(handle)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            node_header,
        ))
        .with_state(state)
}

fn plain_error(status: StatusCode, message: &str, retry_after: &str) -> Response {
    let mut builder = Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header("X-Content-Type-Options", "nosniff");
    if !retry_after.is_empty() {
        builder = builder.header(header::RETRY_AFTER, retry_after);
    }
    builder.body(Body::from(message.to_string())).unwrap()
}

fn camouflage() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header("X-Content-Type-Options", "nosniff")
        .body(Body::from(CAMOUFLAGE))
        .unwrap()
}

async fn read_body(body: Body, max: usize) -> Result<Bytes, Response> {
    let mut collected = Vec::with_capacity(512);
    let mut stream = body.into_data_stream();
    use futures_util::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|_| plain_error(StatusCode::BAD_REQUEST, "bad request body", ""))?;
        if collected.len() + chunk.len() > max {
            return Err(plain_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body too large",
                "",
            ));
        }
        collected.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(collected))
}

fn cache_key(provider: &str, query: &dns::DnsQuery) -> String {
    format!("{provider}|{}", URL_SAFE_NO_PAD.encode(&query.key))
}

fn apply_common_headers(
    mut builder: axum::http::response::Builder,
    cache_control: &str,
    vary: bool,
    x_cache: Option<&str>,
) -> axum::http::response::Builder {
    builder = builder.header(header::CACHE_CONTROL, cache_control);
    if vary {
        builder = builder.header(header::VARY, "Accept");
    }
    if let Some(value) = x_cache {
        builder = builder.header("X-Cache", value);
    }
    builder
}

fn cached_response(
    state: &AppState,
    entry: &CacheEntry,
    id: u16,
    method: &str,
    accept: &str,
) -> Response {
    let elapsed = entry.fetched_at.elapsed().as_secs().min(u32::MAX as u64) as u32;
    let body = dns::rewrite_cached_response(&entry.body, elapsed, id);
    let (cache_control, vary) = state.config.cache_control(method, accept);
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, entry.content_type.as_str());
    builder = apply_common_headers(builder, &cache_control, vary, Some("HIT"));
    builder.body(Body::from(body)).unwrap()
}

async fn metrics(state: &AppState) -> Response {
    let providers: serde_json::Map<String, Value> = state
        .upstream
        .snapshots()
        .into_iter()
        .map(|(name, healthy, failures)| {
            (
                name,
                json!({ "healthy": healthy, "consecutive_failures": failures }),
            )
        })
        .collect();
    let mut value = json!({
        "version": crate::version(),
        "node": state.config.node_name,
        "in_flight": state.in_flight_num.load(Ordering::Relaxed),
        "total_requests": state.total_requests.load(Ordering::Relaxed),
        "upstream_errors": state.upstream_errors.load(Ordering::Relaxed),
        "uptime_seconds": state.started_at.elapsed().as_secs(),
        "max_in_flight": state.config.max_in_flight,
        "max_rps": state.config.max_rps,
        "providers": providers,
    });
    if let Some(cache) = &state.cache {
        value["cache_hits"] = json!(cache.hits());
        value["cache_misses"] = json!(cache.misses());
        value["cache_entries"] = json!(cache.len());
        value["cache_bytes"] = json!(cache.size_bytes());
        value["cache_max_ttl"] = json!(state.config.cache_max_ttl);
        value["cache_max_bytes"] = json!(64 * 1024 * 1024);
    } else {
        value["cache_entries"] = json!(0);
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(value.to_string()))
        .unwrap()
}

async fn handle(State(state): State<Arc<AppState>>, request: Request<Body>) -> Response {
    let started = Instant::now();
    let _in_flight = match state.in_flight.try_acquire() {
        Ok(permit) => permit,
        Err(_) => return plain_error(StatusCode::SERVICE_UNAVAILABLE, "server busy", "1"),
    };
    state.in_flight_num.fetch_add(1, Ordering::Relaxed);
    state.total_requests.fetch_add(1, Ordering::Relaxed);
    let _guard = InFlightGuard(&state);

    if state.too_many_requests() {
        return plain_error(StatusCode::TOO_MANY_REQUESTS, "rate limited", "1");
    }

    let (parts, body) = request.into_parts();
    // HTTP/2 没有 Host 头，主机名只在 :authority 里；只读 HOST 会让
    // 配了 ALLOWED_HOSTS 的 HTTP/2 请求全部落到伪装 404
    let host_header = parts
        .headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let host = host_header
        .or_else(|| {
            parts
                .uri
                .authority()
                .map(|authority| authority.as_str().to_owned())
        })
        .unwrap_or_default();
    if !state.config.host_allowed(&host) {
        return camouflage();
    }

    let path = parts.uri.path();
    if !state.config.health_path.is_empty() && path == state.config.health_path {
        // 带上构建版本与节点名：多源站部署时能直接看出是哪台机器应答
        let mut body = format!("ok {}", crate::version());
        if !state.config.node_name.is_empty() {
            body.push_str(" node=");
            body.push_str(&state.config.node_name);
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(body))
            .unwrap();
    }
    if !state.config.metrics_path.is_empty() && path == state.config.metrics_path {
        return metrics(&state).await;
    }

    let raw_query = parts.uri.query().unwrap_or_default();
    let mut route_path = path;
    let provider = match state.config.resolve_provider(route_path) {
        Some(provider) => provider.to_string(),
        None if (path == "/" || path.is_empty())
            && is_do_h_request(
                &parts.method,
                &header_value(&parts.headers, header::ACCEPT),
                &header_value(&parts.headers, header::CONTENT_TYPE),
            ) =>
        {
            route_path = "/dns-query";
            match state.config.resolve_provider(route_path) {
                Some(provider) => provider.to_string(),
                None => return camouflage(),
            }
        }
        None => return camouflage(),
    };

    let body_bytes = if parts.method != Method::GET && parts.method != Method::HEAD {
        let declared_too_large = parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
            .is_some_and(|len| len > MAX_BODY_BYTES);
        if declared_too_large {
            return plain_error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large", "");
        }
        match tokio::time::timeout(
            Duration::from_secs(state.config.read_timeout.max(1)),
            read_body(body, MAX_BODY_BYTES),
        )
        .await
        {
            Ok(Ok(body)) => Some(body),
            Ok(Err(response)) => return response,
            Err(_) => return plain_error(StatusCode::REQUEST_TIMEOUT, "request body timeout", ""),
        }
    } else {
        None
    };

    let wire_body = if parts.method == Method::GET || parts.method == Method::HEAD {
        dns::decode_get_body(raw_query)
    } else {
        body_bytes.as_ref().map(|body| body.to_vec())
    };
    let query = wire_body.as_deref().and_then(dns::parse_query);
    let key = query.as_ref().map(|query| cache_key(&provider, query));

    if let (Some(cache), Some(key), Some(query)) = (&state.cache, key.as_ref(), query.as_ref()) {
        if let Some(entry) = cache.get(key) {
            if state.config.verbose {
                tracing::info!(
                    method = %parts.method,
                    path = path,
                    cache = "HIT",
                    elapsed_ms = started.elapsed().as_millis(),
                    "request"
                );
            }
            return cached_response(
                &state,
                &entry,
                query.id,
                parts.method.as_str(),
                &header_value(&parts.headers, header::ACCEPT),
            );
        }
    }

    let (primary_path, target) = match state.config.resolve_target(route_path, raw_query) {
        Some((_, target)) => (route_path, target),
        None => return camouflage(),
    };
    let _ = primary_path;
    let accept = header_value(&parts.headers, header::ACCEPT);
    let mut last_status = None;
    let mut last_error = String::new();
    let candidates = state.upstream.candidates(&provider, &state.config.failover);

    for candidate in candidates {
        let target = if candidate == provider.as_str() {
            target.clone()
        } else {
            match state.config.provider_target(candidate, raw_query) {
                Some(target) => target,
                None => continue,
            }
        };
        match state
            .upstream
            .send(
                &parts.method,
                target,
                &parts.headers,
                body_bytes.clone(),
                MAX_BODY_BYTES,
            )
            .await
        {
            Ok(response) => {
                let retryable = response.status.is_server_error()
                    || response.status == StatusCode::TOO_MANY_REQUESTS;
                if retryable {
                    state.upstream.record(candidate, false);
                    last_status = Some(response.status);
                    last_error = format!("{candidate} 返回 {}", response.status);
                    continue;
                }
                state.upstream.record(candidate, true);
                let content_type = response
                    .headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let mut ttl = query.as_ref().and_then(|query| {
                    dns::cacheable_ttl(
                        query,
                        &response.body,
                        &content_type,
                        state.config.cache_max_ttl.min(u32::MAX as u64) as u32,
                    )
                });
                // 只缓存正常应答；错误响应即使带了可解析的 DNS 体也不能当 200 回放
                if response.status == StatusCode::OK {
                    if let Some(cache) = &state.cache {
                        if let (Some(key), Some(ttl)) = (key.as_ref(), ttl.take()) {
                            cache.put(
                                key.clone(),
                                CacheEntry {
                                    body: response.body.to_vec(),
                                    content_type: content_type.clone(),
                                    fetched_at: Instant::now(),
                                    ttl,
                                },
                            );
                        }
                    }
                }
                let (cache_control, vary) =
                    state.config.cache_control(parts.method.as_str(), &accept);
                let mut builder = Response::builder().status(response.status);
                for (name, value) in &response.headers {
                    // cache-control / vary 由 apply_common_headers 统一设置：
                    // 上游自己也带了 max-age 时直接追加会出现重复头
                    if RESPONSE_HOP_HEADERS.contains(&name.as_str())
                        || *name == header::CACHE_CONTROL
                        || *name == header::VARY
                    {
                        continue;
                    }
                    builder = builder.header(name, value);
                }
                builder = apply_common_headers(
                    builder,
                    &cache_control,
                    vary,
                    key.as_ref().map(|_| "MISS"),
                );
                if state.config.verbose {
                    tracing::info!(
                        method = %parts.method,
                        path = path,
                        status = response.status.as_u16(),
                        bytes = response.body.len(),
                        elapsed_ms = started.elapsed().as_millis(),
                        "request"
                    );
                }
                return builder.body(Body::from(response.body)).unwrap();
            }
            Err(error) => {
                state.upstream.record(candidate, false);
                last_error = format!("{candidate}: {error:#}");
            }
        }
    }

    state.upstream_errors.fetch_add(1, Ordering::Relaxed);
    if state.config.verbose {
        tracing::warn!(path = path, error = %last_error, "upstream failed");
    }
    let status = if last_status.is_some() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::BAD_GATEWAY
    };
    plain_error(status, "upstream error", "2")
}

struct InFlightGuard<'a>(&'a Arc<AppState>);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.in_flight_num.fetch_sub(1, Ordering::Relaxed);
    }
}
