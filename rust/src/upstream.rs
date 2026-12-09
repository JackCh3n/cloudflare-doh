use std::{
    borrow::Cow,
    collections::HashMap,
    net::IpAddr,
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
    /// 仅测试使用：允许 HTTPS 重定向到私有地址（本地 mock），生产环境必须为 false
    allow_private_redirects: bool,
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
            let certs = reqwest::Certificate::from_pem_bundle(&pem)
                .context("UPSTREAM_CA_FILE 不是有效 PEM 证书")?;
            if certs.is_empty() {
                anyhow::bail!("UPSTREAM_CA_FILE 中没有证书");
            }
            // PEM bundle 可能包含多张 CA；全部加入信任库，不能只取第一张
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
        let client = builder.build()?;
        let allow_private_redirects =
            std::env::var("UPSTREAM_ALLOW_PRIVATE_REDIRECTS").as_deref() == Ok("1");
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
            allow_private_redirects,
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
                    validate_redirect(&next, self.allow_private_redirects).await?;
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

/// 重定向只允许 HTTPS 公网地址，防止上游把代理引导到内网、本机或明文服务。
/// 这里解析一次做校验，reqwest 建连时会再解析，无法完全消除 DNS rebinding 窗口；
/// 初始上游来自受信任配置，风险主要在不可信重定向。
async fn validate_redirect(target: &Url, allow_private: bool) -> Result<()> {
    if target.scheme() != "https" {
        anyhow::bail!("上游重定向到非 HTTPS 地址，已阻止");
    }
    if !target.username().is_empty() || target.password().is_some() {
        anyhow::bail!("上游重定向地址包含用户信息，已阻止");
    }
    if allow_private {
        return Ok(());
    }
    let host = target.host_str().context("上游重定向缺少主机名")?;
    let port = target.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("解析上游重定向主机失败: {host}"))?;
    let mut found = false;
    for addr in addrs {
        found = true;
        if !is_public_ip(addr.ip()) {
            anyhow::bail!("上游重定向到非公网地址，已阻止: {addr}");
        }
    }
    if !found {
        anyhow::bail!("上游重定向主机没有解析结果");
    }
    Ok(())
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || (octets[0] == 100 && (octets[1] & 0xc0) == 0x40))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let segments = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segments[0] & 0xffc0) == 0xfe80
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] == 0x2001 && segments[1] == 0x0db8))
        }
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
    async fn redirect_validation_blocks_non_public_targets() {
        for raw in [
            "http://example.com/next",
            "https://127.0.0.1/next",
            "https://10.0.0.1/next",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/next",
            "https://[fc00::1]/next",
        ] {
            assert!(
                validate_redirect(&Url::parse(raw).unwrap(), false)
                    .await
                    .is_err(),
                "{raw}"
            );
        }
        // 测试开关只用于本地 mock：仍禁止明文降级，但允许 HTTPS 回环
        assert!(
            validate_redirect(&Url::parse("https://127.0.0.1/next").unwrap(), true)
                .await
                .is_ok()
        );
        assert!(
            validate_redirect(&Url::parse("http://127.0.0.1/next").unwrap(), true)
                .await
                .is_err()
        );
    }
}
