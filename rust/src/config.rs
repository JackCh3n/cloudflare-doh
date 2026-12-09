//! Runtime configuration and startup-compiled DoH routes.
//!
//! Paths passed to the resolver must be escaped paths (for axum, use
//! `request.uri().path()`), not decoded paths. This keeps encoded `?` and `#`
//! from becoming query or fragment delimiters when the upstream URL is built.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::str::FromStr;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use url::Url;

/// One upstream and its path rewrites, equivalent to the Go `Mapping`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Mapping {
    pub target_domain: String,
    pub path_mapping: BTreeMap<String, String>,
}

impl Mapping {
    /// The endpoint used for bare paths and failover requests.
    fn endpoint_path(&self) -> String {
        for key in ["/dns-query", "/query-dns"] {
            if let Some(value) = self.path_mapping.get(key) {
                if !value.is_empty() {
                    return format!("/{}", value.trim_start_matches('/'));
                }
            }
        }
        "/dns-query".to_owned()
    }
}

#[derive(Debug, Clone)]
struct CompiledTarget {
    provider: String,
    url: Url,
}

/// Runtime configuration. Public fields may be adjusted before calling the
/// private route compiler (as `Config::from_env` does automatically).
#[derive(Debug, Clone)]
pub struct Config {
    pub mappings: BTreeMap<String, Mapping>,
    pub allowed_hosts: Vec<String>,
    pub default_upstream: String,
    pub cache_ttl: u64,
    pub verbose: bool,
    pub health_path: String,
    pub metrics_path: String,
    /// 节点标识（多源站部署时用于区分，如 jp / kr）
    pub node_name: String,
    pub max_in_flight: usize,
    pub max_conns_per_host: usize,
    pub max_rps: usize,
    pub mem_limit_mb: i64,
    pub read_timeout: u64,
    pub write_timeout: u64,
    pub cache_max_ttl: u64,
    pub cache_entries: usize,
    pub cb_threshold: u32,
    pub cb_cooldown: Duration,
    pub failover: Vec<String>,

    // Sorted longest-first so dynamic paths do not sort on every request.
    prefixes: Vec<String>,
    exact_targets: BTreeMap<String, CompiledTarget>,
    provider_targets: BTreeMap<String, Url>,
}

impl Default for Config {
    fn default() -> Self {
        let mut config = Self {
            mappings: default_mappings(),
            allowed_hosts: Vec::new(),
            default_upstream: "cloudflare".to_owned(),
            cache_ttl: 0,
            verbose: false,
            health_path: String::new(),
            metrics_path: String::new(),
            node_name: String::new(),
            max_in_flight: 512,
            max_conns_per_host: 64,
            max_rps: 0,
            mem_limit_mb: 512,
            read_timeout: 20,
            write_timeout: 60,
            cache_max_ttl: 300,
            cache_entries: 10000,
            cb_threshold: 5,
            cb_cooldown: Duration::from_secs(30),
            failover: Vec::new(),
            prefixes: Vec::new(),
            exact_targets: BTreeMap::new(),
            provider_targets: BTreeMap::new(),
        };
        config.failover = config.validated_failover("cloudflare,google,adguard");
        config.compile_targets();
        config
    }
}

impl Config {
    /// Load configuration from the process environment, then compile routes.
    /// Like the Go loader, malformed or empty `DOMAIN_MAPPINGS` falls back to
    /// the built-in mappings, and malformed integers use their defaults.
    pub fn from_env() -> Result<Self> {
        Self::from_env_with(|key| std::env::var(key).ok())
    }

    fn from_env_with<F>(get: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let value = |key: &str| get(key).unwrap_or_default();
        let mut config = Self::default();

        let raw_mappings = value("DOMAIN_MAPPINGS");
        let raw_mappings = raw_mappings.trim();
        if !raw_mappings.is_empty() {
            match serde_json::from_str::<BTreeMap<String, Mapping>>(raw_mappings) {
                Ok(parsed) if !parsed.is_empty() => config.mappings = parsed,
                Ok(_) => {}
                Err(error) => {
                    eprintln!("DOMAIN_MAPPINGS 解析失败，回退默认映射: {error}");
                }
            }
        }

        config.failover = config.validated_failover(&value("FAILOVER_CHAIN"));

        config.allowed_hosts = value("ALLOWED_HOSTS")
            .split(',')
            .filter_map(normalize_allowed_host)
            .collect();

        if let Some(upstream) = non_empty_trimmed(&value("DEFAULT_UPSTREAM")) {
            config.default_upstream = upstream.to_lowercase();
            if let Some(stripped) = config.default_upstream.strip_prefix('/') {
                config.default_upstream = stripped.to_owned();
            }
        }

        config.cache_ttl = env_unsigned(&value("CACHE_TTL"), 0, 0);
        config.verbose = value("VERBOSE") == "1";
        config.health_path = value("HEALTH_PATH").trim().to_owned();
        config.metrics_path = value("METRICS_PATH").trim().to_owned();
        config.node_name = value("NODE_NAME").trim().to_owned();
        config.max_in_flight = env_unsigned(&value("MAX_INFLIGHT"), 512, 512);
        config.max_conns_per_host = env_unsigned(&value("MAX_CONNS_PER_HOST"), 64, 64);
        config.max_rps = env_unsigned(&value("MAX_RPS"), 0, 0);
        config.mem_limit_mb = env_int(&value("MEM_LIMIT_MB"), 512).unwrap_or(512);
        config.read_timeout = env_unsigned(&value("READ_TIMEOUT_SEC"), 20, 20);
        config.write_timeout = env_unsigned(&value("WRITE_TIMEOUT_SEC"), 60, 60);
        config.cache_max_ttl = env_unsigned(&value("CACHE_MAX_TTL"), 300, 0);
        config.cache_entries = env_unsigned(&value("CACHE_ENTRIES"), 10000, 0);
        config.cb_threshold = env_unsigned(&value("CB_THRESHOLD"), 5, 5);
        let cooldown = env_int(&value("CB_COOLDOWN_SEC"), 30).unwrap_or(30);
        config.cb_cooldown = Duration::from_secs(cooldown.max(0) as u64);

        config.compile_targets();
        Ok(config)
    }

    fn validated_failover(&self, chain: &str) -> Vec<String> {
        let chain = chain.trim();
        let chain = if chain.is_empty() {
            "cloudflare,google,adguard"
        } else {
            chain
        };
        let mut seen = BTreeSet::new();
        let mut failover = Vec::new();
        for item in chain.split(',') {
            let name = item.trim().to_lowercase();
            let name = name.trim_matches(['/', ' ']);
            if name.is_empty() {
                continue;
            }
            let valid = self
                .mappings
                .get(&format!("/{name}"))
                .is_some_and(|mapping| !mapping.target_domain.is_empty());
            if !valid {
                eprintln!("FAILOVER_CHAIN 里的 {name:?} 不在映射表中，忽略");
            } else if seen.insert(name.to_owned()) {
                failover.push(name.to_owned());
            }
        }
        failover
    }

    /// Resolve only the upstream name, without allocating a target URL.
    pub fn resolve_provider(&self, path: &str) -> Option<&str> {
        if let Some(target) = self.exact_targets.get(path) {
            return Some(target.provider.as_str());
        }
        if let Some(prefix) = self.longest_prefix(path) {
            let mapping = self.mappings.get(prefix)?;
            if mapping.target_domain.is_empty() {
                return None;
            }
            return prefix.strip_prefix('/');
        }
        if is_bare_dns_path(path) {
            let provider = self.default_provider()?;
            let mapping = self.mappings.get(&format!("/{provider}"))?;
            if !mapping.target_domain.is_empty() {
                return Some(provider);
            }
        }
        None
    }

    /// Resolve a request to its upstream name and fully built target URL.
    pub fn resolve_target(&self, path: &str, raw_query: &str) -> Option<(String, Url)> {
        if let Some(target) = self.exact_targets.get(path) {
            return Some((
                target.provider.clone(),
                with_query(target.url.clone(), raw_query),
            ));
        }
        if self.longest_prefix(path).is_none() && is_bare_dns_path(path) {
            let provider = self.default_provider()?;
            let base = self.provider_targets.get(provider)?.clone();
            return Some((provider.to_owned(), with_query(base, raw_query)));
        }

        let prefix = self.longest_prefix(path)?;
        let mapping = self.mappings.get(prefix)?;
        if mapping.target_domain.is_empty() {
            return None;
        }

        let rest = &path[prefix.len()..];
        let mut target_path = rest.to_owned();
        let mut keys: Vec<&str> = mapping.path_mapping.keys().map(String::as_str).collect();
        keys.sort_by_key(|key| std::cmp::Reverse(key.len()));
        for key in keys {
            if let Some(suffix) = rest.strip_prefix(key) {
                target_path = format!("{}{suffix}", mapping.path_mapping[key]);
                break;
            }
        }
        let target_path = normalize_target_path(&target_path);
        let target = format!("https://{}{target_path}", mapping.target_domain);
        let url = with_query(Url::parse(&target).ok()?, raw_query);
        Some((prefix.strip_prefix('/')?.to_owned(), url))
    }

    /// Build the canonical DoH endpoint for a provider (bare paths/failover).
    pub fn provider_target(&self, provider: &str, raw_query: &str) -> Option<Url> {
        let name = provider.strip_prefix('/').unwrap_or(provider);
        if let Some(base) = self.provider_targets.get(name) {
            return Some(with_query(base.clone(), raw_query));
        }
        let mapping = self.mappings.get(&format!("/{name}"))?;
        if mapping.target_domain.is_empty() {
            return None;
        }
        let target = format!(
            "https://{}{}",
            mapping.target_domain,
            mapping.endpoint_path()
        );
        Some(with_query(Url::parse(&target).ok()?, raw_query))
    }

    /// Check a request Host against the case-insensitive, port-free allowlist.
    pub fn host_allowed(&self, host: &str) -> bool {
        if self.allowed_hosts.is_empty() {
            return true;
        }
        let host = normalize_request_host(host);
        self.allowed_hosts.iter().any(|allowed| allowed == &host)
    }

    /// Compute the response cache policy and whether `Vary: Accept` is needed.
    pub fn cache_control(&self, method: &str, accept: &str) -> (String, bool) {
        if self.cache_ttl > 0
            && method == "GET"
            && accept.to_lowercase().contains("application/dns-message")
        {
            (format!("public, max-age={}", self.cache_ttl), true)
        } else {
            ("no-store".to_owned(), false)
        }
    }

    fn default_provider(&self) -> Option<&str> {
        Some(
            self.default_upstream
                .strip_prefix('/')
                .unwrap_or(&self.default_upstream),
        )
    }

    fn longest_prefix(&self, path: &str) -> Option<&str> {
        self.prefixes
            .iter()
            .find(|prefix| path.starts_with(prefix.as_str()))
            .map(String::as_str)
    }

    /// Compile standard routes and provider endpoints once at startup.
    fn compile_targets(&mut self) {
        self.exact_targets.clear();
        self.provider_targets.clear();
        self.prefixes = self.mappings.keys().cloned().collect();
        self.prefixes
            .sort_by_key(|prefix| std::cmp::Reverse(prefix.len()));

        for prefix in self.prefixes.clone() {
            let mapping = &self.mappings[&prefix];
            if mapping.target_domain.is_empty() {
                continue;
            }
            let provider = prefix.strip_prefix('/').unwrap_or(&prefix);
            let base = format!(
                "https://{}{}",
                mapping.target_domain,
                mapping.endpoint_path()
            );
            if let Ok(base) = Url::parse(&base) {
                self.provider_targets
                    .entry(provider.to_owned())
                    .or_insert(base);
            }

            // Collect first: `mapping` immutably borrows `self` while the
            // compiled tables are being populated.
            let mut additions = Vec::new();
            let mut add = |path: String, target_path: String| {
                if self.exact_targets.contains_key(&path) {
                    return;
                }
                let target = format!("https://{}{target_path}", mapping.target_domain);
                if let Ok(url) = Url::parse(&target) {
                    additions.push((
                        path,
                        CompiledTarget {
                            provider: provider.to_owned(),
                            url,
                        },
                    ));
                }
            };
            add(prefix.clone(), "/".to_owned());
            if !prefix.ends_with('/') {
                add(format!("{prefix}/"), "/".to_owned());
            }
            for (from, to) in &mapping.path_mapping {
                add(join_route_path(&prefix, from), normalize_target_path(to));
            }
            self.exact_targets.extend(additions);
        }

        let default_provider = self.default_provider().map(str::to_owned);
        if let Some(provider) = default_provider {
            if let Some(base) = self.provider_targets.get(&provider) {
                for path in ["/dns-query", "/query-dns"] {
                    self.exact_targets
                        .entry(path.to_owned())
                        .or_insert_with(|| CompiledTarget {
                            provider: provider.clone(),
                            url: base.clone(),
                        });
                }
            }
        }
    }
}

fn default_mappings() -> BTreeMap<String, Mapping> {
    [
        ("/google", "dns.google"),
        ("/cloudflare", "one.one.one.one"),
        ("/quad9", "dns.quad9.net"),
        ("/adguard", "dns.adguard-dns.com"),
        ("/dnspod", "doh.pub"),
        ("/alidns", "dns.alidns.com"),
    ]
    .into_iter()
    .map(|(prefix, domain)| {
        let mut path_mapping = BTreeMap::from([("/query-dns".to_owned(), "/dns-query".to_owned())]);
        if prefix == "/dnspod" {
            path_mapping.insert("/dns-query".to_owned(), "/dns-query".to_owned());
        }
        (
            prefix.to_owned(),
            Mapping {
                target_domain: domain.to_owned(),
                path_mapping,
            },
        )
    })
    .collect()
}

fn join_route_path(prefix: &str, rest: &str) -> String {
    if prefix.ends_with('/') {
        format!("{prefix}{}", rest.strip_prefix('/').unwrap_or(rest))
    } else if rest.starts_with('/') {
        format!("{prefix}{rest}")
    } else {
        format!("{prefix}/{rest}")
    }
}

fn normalize_target_path(path: &str) -> String {
    if path.is_empty() {
        "/".to_owned()
    } else if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    }
}

fn is_bare_dns_path(path: &str) -> bool {
    matches!(path.trim_end_matches('/'), "/dns-query" | "/query-dns")
}

fn with_query(mut url: Url, raw_query: &str) -> Url {
    if raw_query.is_empty() {
        url.set_query(None);
    } else {
        url.set_query(Some(raw_query));
    }
    url
}

fn non_empty_trimmed(value: &str) -> Option<&str> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn env_int(raw: &str, default: i64) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Some(default);
    }
    match raw.parse::<i64>() {
        Ok(value) => Some(value),
        Err(_) => {
            eprintln!("{raw:?} 非法，使用默认值 {default}");
            Some(default)
        }
    }
}

/// Parse an unsigned setting while retaining the Go loader's distinction
/// between malformed input (use `default`) and non-positive input (use
/// `non_positive`, usually zero for disabled limits or the server default).
fn env_unsigned<T>(raw: &str, default: T, non_positive: T) -> T
where
    T: FromStr + Copy + Display,
{
    let raw = raw.trim();
    if raw.is_empty() {
        return default;
    }
    match raw.parse::<i128>() {
        Ok(value) if value > 0 => value.to_string().parse().unwrap_or(default),
        Ok(_) => non_positive,
        Err(_) => {
            eprintln!("{raw:?} 非法，使用默认值 {}", default);
            default
        }
    }
}

fn normalize_allowed_host(host: &str) -> Option<String> {
    let host = host.trim().to_lowercase();
    if host.is_empty() {
        None
    } else {
        Some(normalize_request_host(&host))
    }
}

/// Match `net.SplitHostPort` for normal Host headers, including bracketed IPv6.
/// An invalid unbracketed IPv6 address is left intact rather than truncated.
fn normalize_request_host(host: &str) -> String {
    let host = host.to_lowercase();
    if host.starts_with('[') {
        if let Some(close) = host.find(']') {
            let suffix = &host[close + 1..];
            if suffix.starts_with(':') && suffix.matches(':').count() == 1 {
                return host[1..close].to_owned();
            }
        }
        return host;
    }
    if host.matches(':').count() == 1 {
        if let Some((name, _port)) = host.rsplit_once(':') {
            return name.to_owned();
        }
    }
    host
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(config: &Config, path: &str, query: &str) -> Option<String> {
        config
            .resolve_target(path, query)
            .map(|(_, url)| url.to_string())
    }

    #[test]
    fn default_mappings_match_go() {
        let config = Config::default();
        let expected = [
            ("/google", "dns.google"),
            ("/cloudflare", "one.one.one.one"),
            ("/quad9", "dns.quad9.net"),
            ("/adguard", "dns.adguard-dns.com"),
            ("/dnspod", "doh.pub"),
            ("/alidns", "dns.alidns.com"),
        ];
        assert_eq!(config.mappings.len(), expected.len());
        for (prefix, domain) in expected {
            let mapping = &config.mappings[prefix];
            assert_eq!(mapping.target_domain, domain);
            assert_eq!(mapping.path_mapping["/query-dns"], "/dns-query");
            assert_eq!(
                mapping.path_mapping.contains_key("/dns-query"),
                prefix == "/dnspod"
            );
            assert_eq!(
                target(&config, &format!("{prefix}/query-dns"), "dns=abc"),
                Some(format!("https://{domain}/dns-query?dns=abc"))
            );
            assert_eq!(
                config.resolve_provider(&format!("{prefix}/query-dns")),
                Some(&prefix[1..])
            );
        }
    }

    #[test]
    fn environment_defaults_match_go() {
        let config = Config::from_env_with(|_| None).unwrap();
        assert_eq!(config.default_upstream, "cloudflare");
        assert_eq!(config.cache_ttl, 0);
        assert!(!config.verbose);
        assert!(config.health_path.is_empty());
        assert!(config.metrics_path.is_empty());
        assert_eq!(config.max_in_flight, 512);
        assert_eq!(config.max_conns_per_host, 64);
        assert_eq!(config.max_rps, 0);
        assert_eq!(config.mem_limit_mb, 512);
        assert_eq!(config.read_timeout, 20);
        assert_eq!(config.write_timeout, 60);
        assert_eq!(config.cache_max_ttl, 300);
        assert_eq!(config.cache_entries, 10000);
        assert_eq!(config.cb_threshold, 5);
        assert_eq!(config.cb_cooldown, Duration::from_secs(30));
        assert_eq!(config.failover, ["cloudflare", "google", "adguard"]);
        assert!(config.allowed_hosts.is_empty());
    }

    #[test]
    fn longest_prefix_wins_for_dynamic_and_exact_paths() {
        let mut config = Config::default();
        config.mappings.insert(
            "/google/v2".to_owned(),
            Mapping {
                target_domain: "v2.example.com".to_owned(),
                path_mapping: BTreeMap::from([("/query-dns".to_owned(), "/lookup".to_owned())]),
            },
        );
        config.mappings.insert(
            "/google/v2/special".to_owned(),
            Mapping {
                target_domain: "special.example.com".to_owned(),
                path_mapping: BTreeMap::new(),
            },
        );
        config.compile_targets();

        assert_eq!(
            config.resolve_provider("/google/v2/query-dns"),
            Some("google/v2")
        );
        assert_eq!(
            target(&config, "/google/v2/query-dns", "dns=abc"),
            Some("https://v2.example.com/lookup?dns=abc".to_owned())
        );
        assert_eq!(
            target(&config, "/google/v2/special", ""),
            Some("https://special.example.com/".to_owned())
        );
        assert_eq!(
            target(&config, "/google/v2/special/other", ""),
            Some("https://special.example.com/other".to_owned())
        );
        // Byte-prefix matching, not path-segment matching, is intentional.
        assert_eq!(config.resolve_provider("/google-v2/query"), Some("google"));
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn bare_paths_use_default_upstream() {
        let mut config = Config::default();
        config.default_upstream = "google".to_owned();
        config.compile_targets();
        for path in ["/dns-query", "/query-dns", "/dns-query/", "/query-dns///"] {
            assert_eq!(config.resolve_provider(path), Some("google"));
            assert_eq!(
                target(&config, path, "dns=abc"),
                Some("https://dns.google/dns-query?dns=abc".to_owned())
            );
        }
        config.default_upstream = "missing".to_owned();
        config.compile_targets();
        assert_eq!(config.resolve_provider("/dns-query"), None);
        assert_eq!(target(&config, "/query-dns", ""), None);
        assert_eq!(target(&config, "/", ""), None);
        assert_eq!(target(&config, "/unknown/path", ""), None);
    }

    #[test]
    fn custom_mapping_uses_longest_path_key_and_preserves_escapes() {
        let env = |key: &str| match key {
            "DOMAIN_MAPPINGS" => Some(
                r#"{
                    "/next": {
                        "targetDomain": "dns.nextdns.io",
                        "pathMapping": {
                            "/query": "/short",
                            "/query-dns": "/profile%2Fabc",
                            "": "/root"
                        }
                    },
                    "/empty": {"targetDomain": ""}
                }"#
                .to_owned(),
            ),
            "FAILOVER_CHAIN" => Some(" /NEXT/, next, missing ".to_owned()),
            "DEFAULT_UPSTREAM" => Some(" /NEXT ".to_owned()),
            _ => None,
        };
        let config = Config::from_env_with(env).unwrap();
        assert_eq!(config.mappings.len(), 2);
        assert_eq!(config.default_upstream, "next");
        assert_eq!(config.failover, ["next"]);
        assert_eq!(
            target(&config, "/next/query-dns/extra", "dns=a%2Fb%3D"),
            Some("https://dns.nextdns.io/profile%2Fabc/extra?dns=a%2Fb%3D".to_owned())
        );
        assert_eq!(
            target(&config, "/next/query", ""),
            Some("https://dns.nextdns.io/short".to_owned())
        );
        assert_eq!(
            target(&config, "/next/other", ""),
            Some("https://dns.nextdns.io/root/other".to_owned())
        );
        assert_eq!(
            target(&config, "/next/a%3Fb%23c", "x=1"),
            Some("https://dns.nextdns.io/root/a%3Fb%23c?x=1".to_owned())
        );
        assert_eq!(
            target(&config, "/dns-query", ""),
            Some("https://dns.nextdns.io/profile%2Fabc".to_owned())
        );
        assert_eq!(
            config
                .provider_target("/next", "dns=abc")
                .map(|u| u.to_string()),
            Some("https://dns.nextdns.io/profile%2Fabc?dns=abc".to_owned())
        );
        assert_eq!(target(&config, "/empty/dns-query", ""), None);
        assert_eq!(config.resolve_provider("/empty/dns-query"), None);
    }

    #[test]
    fn malformed_or_empty_mapping_override_falls_back() {
        for raw in ["not json", "{}", "null", "[]"] {
            let config =
                Config::from_env_with(|key| (key == "DOMAIN_MAPPINGS").then(|| raw.to_owned()))
                    .unwrap();
            assert_eq!(config.mappings, default_mappings());
            assert_eq!(
                target(&config, "/google/query-dns", ""),
                Some("https://dns.google/dns-query".to_owned())
            );
        }
    }

    #[test]
    fn numeric_environment_parsing_matches_go() {
        let values = BTreeMap::from([
            ("CACHE_TTL", " 60 "),
            ("VERBOSE", "1"),
            ("HEALTH_PATH", " /healthz "),
            ("METRICS_PATH", " /metrics "),
            ("NODE_NAME", " jp "),
            ("MAX_INFLIGHT", "-1"),
            ("MAX_CONNS_PER_HOST", "bad"),
            ("MAX_RPS", "0"),
            ("MEM_LIMIT_MB", "1024"),
            ("READ_TIMEOUT_SEC", "0"),
            ("WRITE_TIMEOUT_SEC", "-2"),
            ("CACHE_MAX_TTL", "-5"),
            ("CACHE_ENTRIES", "42"),
            ("CB_THRESHOLD", "7"),
            ("CB_COOLDOWN_SEC", "12"),
        ]);
        let config = Config::from_env_with(|key| values.get(key).map(|v| (*v).to_owned())).unwrap();
        assert_eq!(config.cache_ttl, 60);
        assert!(config.verbose);
        assert_eq!(config.health_path, "/healthz");
        assert_eq!(config.metrics_path, "/metrics");
        assert_eq!(config.node_name, "jp");
        assert_eq!(config.max_in_flight, 512);
        assert_eq!(config.max_conns_per_host, 64);
        assert_eq!(config.max_rps, 0);
        assert_eq!(config.mem_limit_mb, 1024);
        assert_eq!(config.read_timeout, 20);
        assert_eq!(config.write_timeout, 60);
        assert_eq!(config.cache_max_ttl, 0);
        assert_eq!(config.cache_entries, 42);
        assert_eq!(config.cb_threshold, 7);
        assert_eq!(config.cb_cooldown, Duration::from_secs(12));

        let config = Config::from_env_with(|key| match key {
            "CACHE_TTL" => Some("-1".to_owned()),
            "VERBOSE" => Some("true".to_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.cache_ttl, 0);
        assert!(!config.verbose);
    }

    #[test]
    fn host_allowlist_is_case_insensitive_and_ignores_ports() {
        let mut config = Config::default();
        assert!(config.host_allowed("Anything.Example:443"));
        config.allowed_hosts = vec!["doh.example.com".to_owned(), "::1".to_owned()];
        assert!(config.host_allowed("DOH.Example.COM:443"));
        assert!(config.host_allowed("doh.example.com"));
        assert!(config.host_allowed("[::1]:8443"));
        assert!(!config.host_allowed("evil.example.com"));
        assert!(!config.host_allowed("sub.doh.example.com"));
        assert!(!config.host_allowed("doh.example.com.evil.test"));

        let config = Config::from_env_with(|key| {
            (key == "ALLOWED_HOSTS").then(|| " DOH.Example.com:443, ,[::1]:8443 ".to_owned())
        })
        .unwrap();
        assert_eq!(config.allowed_hosts, ["doh.example.com", "::1"]);
        assert!(config.host_allowed("doh.example.COM:8080"));
    }

    #[test]
    fn cache_control_matches_go() {
        let mut config = Config::default();
        assert_eq!(
            config.cache_control("GET", "application/dns-message"),
            ("no-store".to_owned(), false)
        );
        config.cache_ttl = 30;
        assert_eq!(
            config.cache_control("GET", "application/json, APPLICATION/DNS-MESSAGE"),
            ("public, max-age=30".to_owned(), true)
        );
        assert_eq!(
            config.cache_control("POST", "application/dns-message"),
            ("no-store".to_owned(), false)
        );
        assert_eq!(
            config.cache_control("get", "application/dns-message"),
            ("no-store".to_owned(), false)
        );
        assert_eq!(
            config.cache_control("GET", "application/json"),
            ("no-store".to_owned(), false)
        );
    }
}
