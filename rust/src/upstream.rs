use std::{
    borrow::Cow,
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use http::{header, HeaderMap, Method, StatusCode};
use parking_lot::Mutex;
use reqwest::{Client, Url};
use smallvec::SmallVec;
use tokio::sync::Semaphore;

use crate::config::Config;

const HOP_HEADERS: [&str; 11] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
    "accept-encoding",
];

#[derive(Debug, Default)]
struct HealthState {
    failures: u32,
    open_until: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct ProviderHealth {
    threshold: u32,
    cooldown: Duration,
    state: Mutex<HealthState>,
}

impl ProviderHealth {
    pub fn new(threshold: u32, cooldown: Duration) -> Self {
        Self {
            threshold,
            cooldown,
            state: Mutex::new(HealthState::default()),
        }
    }

    pub fn allow(&self) -> bool {
        if self.threshold == 0 {
            return true;
        }
        let mut state = self.state.lock();
        if let Some(until) = state.open_until {
            if Instant::now() < until {
                return false;
            }
            state.open_until = None;
        }
        true
    }

    pub fn record(&self, success: bool) {
        if self.threshold == 0 {
            return;
        }
        let mut state = self.state.lock();
        if success {
            state.failures = 0;
            state.open_until = None;
            return;
        }
        state.failures = state.failures.saturating_add(1);
        if state.failures >= self.threshold {
            state.open_until = Some(Instant::now() + self.cooldown);
        }
    }

    pub fn snapshot(&self) -> (bool, u32) {
        let state = self.state.lock();
        let healthy = state
            .open_until
            .map_or(true, |until| Instant::now() >= until);
        (healthy, state.failures)
    }
}

pub struct UpstreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: bytes::Bytes,
}

pub struct Upstream {
    client: Client,
    health: Arc<HashMap<String, Arc<ProviderHealth>>>,
    dynamic_health: Mutex<HashMap<String, Arc<ProviderHealth>>>,
    limiters: Arc<HashMap<String, Arc<Semaphore>>>,
    dynamic_limiters: Mutex<HashMap<String, Arc<Semaphore>>>,
    max_conns_per_host: usize,
}

impl Upstream {
    pub fn new(config: &Config) -> Result<Self> {
        let mut builder = Client::builder()
            .pool_max_idle_per_host(config.max_conns_per_host)
            .pool_idle_timeout(Duration::from_secs(90))
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .http2_adaptive_window(true)
            .user_agent(format!("cloudflare-doh-rust/{}", crate::version()));
        if std::env::var("UPSTREAM_HTTP1_ONLY").as_deref() == Ok("1") {
            builder = builder.http1_only();
        }
        if let Ok(path) = std::env::var("UPSTREAM_CA_FILE") {
            let pem = std::fs::read(&path)
                .with_context(|| format!("读取 UPSTREAM_CA_FILE 失败: {path}"))?;
            let cert = reqwest::Certificate::from_pem_bundle(&pem)
                .context("UPSTREAM_CA_FILE 不是有效 PEM 证书")?
                .into_iter()
                .next()
                .context("UPSTREAM_CA_FILE 中没有证书")?;
            builder = builder.add_root_certificate(cert);
        }
        let client = builder.build()?;
        let max_conns_per_host = config.max_conns_per_host.max(1);
        let mut health = HashMap::new();
        let mut limiters = HashMap::new();
        for (prefix, mapping) in &config.mappings {
            let provider = prefix.trim_start_matches('/').to_string();
            health.insert(
                provider,
                Arc::new(ProviderHealth::new(config.cb_threshold, config.cb_cooldown)),
            );
            if let Ok(url) = Url::parse(&format!("https://{}", mapping.target_domain)) {
                if let Some(host) = url.host_str() {
                    limiters
                        .entry(host.to_string())
                        .or_insert_with(|| Arc::new(Semaphore::new(max_conns_per_host)));
                }
            }
        }
        Ok(Self {
            client,
            health: Arc::new(health),
            dynamic_health: Mutex::new(HashMap::new()),
            limiters: Arc::new(limiters),
            dynamic_limiters: Mutex::new(HashMap::new()),
            max_conns_per_host,
        })
    }

    fn health_for(&self, provider: &str) -> Arc<ProviderHealth> {
        if let Some(health) = self.health.get(provider) {
            return health.clone();
        }
        let mut health = self.dynamic_health.lock();
        health
            .entry(provider.to_string())
            .or_insert_with(|| Arc::new(ProviderHealth::new(0, Duration::ZERO)))
            .clone()
    }

    fn limiter_for(&self, host: &str) -> Arc<Semaphore> {
        if let Some(limiter) = self.limiters.get(host) {
            return limiter.clone();
        }
        let mut limiters = self.dynamic_limiters.lock();
        limiters
            .entry(host.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(self.max_conns_per_host)))
            .clone()
    }

    pub fn candidates<'a>(
        &'a self,
        primary: &'a str,
        failover: &'a [String],
    ) -> SmallVec<[&'a str; 4]> {
        let mut out = SmallVec::new();
        if self.health_for(primary).allow() {
            out.push(primary);
        }
        for provider in failover {
            if provider == primary {
                continue;
            }
            if self.health_for(provider).allow() {
                out.push(provider.as_str());
            }
        }
        if out.is_empty() {
            out.push(primary);
        }
        out
    }

    pub fn record(&self, provider: &str, success: bool) {
        self.health_for(provider).record(success);
    }

    pub fn snapshots(&self) -> Vec<(String, bool, u32)> {
        let mut out: Vec<_> = self
            .health
            .iter()
            .map(|(name, health)| {
                let (healthy, failures) = health.snapshot();
                (name.clone(), healthy, failures)
            })
            .collect();
        let dynamic = self.dynamic_health.lock();
        for (name, health) in dynamic.iter() {
            if self.health.contains_key(name) {
                continue;
            }
            let (healthy, failures) = health.snapshot();
            out.push((name.clone(), healthy, failures));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub async fn send(
        &self,
        method: &Method,
        target: Url,
        headers: &HeaderMap,
        body: Option<bytes::Bytes>,
        max_body: usize,
    ) -> Result<UpstreamResponse> {
        tokio::time::timeout(
            Duration::from_secs(15),
            self.send_inner(method, target, headers, body, max_body),
        )
        .await
        .context("上游请求超过 15 秒")?
    }

    async fn send_inner(
        &self,
        method: &Method,
        mut target: Url,
        headers: &HeaderMap,
        mut body: Option<bytes::Bytes>,
        max_body: usize,
    ) -> Result<UpstreamResponse> {
        let mut current_method = method.clone();
        let original_host = target.host_str().unwrap_or_default().to_ascii_lowercase();
        for redirects in 0..10 {
            let host = target.host_str().unwrap_or_default().to_string();
            let limiter = self.limiter_for(&host);
            let _permit = limiter.acquire().await.context("上游连接信号量已关闭")?;
            let mut req = self.client.request(current_method.clone(), target.clone());
            let request_headers: Cow<'_, HeaderMap> =
                if target.host_str().unwrap_or_default().to_ascii_lowercase() != original_host {
                    let mut filtered = headers.clone();
                    filtered.remove(header::AUTHORIZATION);
                    filtered.remove(header::COOKIE);
                    Cow::Owned(filtered)
                } else {
                    Cow::Borrowed(headers)
                };
            for (name, value) in request_headers.iter() {
                if HOP_HEADERS.contains(&name.as_str()) {
                    continue;
                }
                req = req.header(name, value);
            }
            if let Some(body) = body.clone() {
                req = req.body(body);
            }
            let mut response = req.send().await?;
            let status = response.status();
            if status.is_redirection() {
                if let Some(location) = response.headers().get(header::LOCATION) {
                    if redirects == 9 {
                        anyhow::bail!("上游重定向超过 10 次");
                    }
                    let location = location.to_str().context("上游 Location 不是合法文本")?;
                    let next = target.join(location).context("上游 Location 解析失败")?;
                    let mut drained = 0usize;
                    while let Some(chunk) = response.chunk().await? {
                        drained += chunk.len();
                        if drained > max_body {
                            break;
                        }
                    }
                    drop(response);
                    if matches!(
                        status,
                        StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND | StatusCode::SEE_OTHER
                    ) && current_method != Method::GET
                        && current_method != Method::HEAD
                    {
                        current_method = Method::GET;
                        body = None;
                    }
                    target = next;
                    continue;
                }
            }
            let response_headers = response.headers().clone();
            let mut collected = bytes::BytesMut::with_capacity(512);
            while let Some(chunk) = response.chunk().await? {
                if collected.len() + chunk.len() > max_body + 1 {
                    anyhow::bail!("上游响应超过 {max_body} 字节");
                }
                collected.extend_from_slice(&chunk);
            }
            return Ok(UpstreamResponse {
                status,
                headers: response_headers,
                body: collected.freeze(),
            });
        }
        unreachable!("redirect loop always returns or continues")
    }
}

pub fn is_do_h_request(method: &Method, accept: &str, content_type: &str) -> bool {
    let _ = method;
    accept
        .to_ascii_lowercase()
        .contains("application/dns-message")
        || content_type
            .to_ascii_lowercase()
            .contains("application/dns-message")
}

pub fn header_value(headers: &HeaderMap, name: header::HeaderName) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_health_opens_and_recovers() {
        let health = ProviderHealth::new(2, Duration::from_millis(5));
        assert!(health.allow());
        health.record(false);
        assert!(health.allow());
        health.record(false);
        assert!(!health.allow());
        std::thread::sleep(Duration::from_millis(10));
        assert!(health.allow());
        health.record(true);
        assert_eq!(health.snapshot(), (true, 0));
    }

    #[test]
    fn disabled_circuit_breaker_always_allows() {
        let health = ProviderHealth::new(0, Duration::ZERO);
        for _ in 0..10 {
            health.record(false);
            assert!(health.allow());
        }
    }

    #[test]
    fn detects_doh_headers_case_insensitively() {
        assert!(is_do_h_request(&Method::GET, "Application/DNS-Message", ""));
        assert!(is_do_h_request(
            &Method::POST,
            "",
            "application/dns-message"
        ));
        assert!(!is_do_h_request(&Method::GET, "text/html", ""));
    }

    #[tokio::test]
    async fn follows_redirect_without_reqwest_redirect_layer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = socket.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                }
                let response = if index == 0 {
                    "HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                };
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let upstream = Upstream::new(&Config::default()).unwrap();
        let target = Url::parse(&format!("http://{addr}/start")).unwrap();
        let response = upstream
            .send(&Method::GET, target, &HeaderMap::new(), None, 1024)
            .await
            .unwrap();
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(&response.body[..], b"ok");
        server.await.unwrap();
    }
}
