# Rust 版 DoH 代理（主实现）

`rust/` 是自建服务器的 Rust 主实现，Go 优化版保留在 `server/` 作为回退。两端的环境变量、路由、缓存、熔断和故障转移语义保持一致。

## 构建

```bash
cargo fmt --manifest-path rust/Cargo.toml -- --check
cargo test --manifest-path rust/Cargo.toml --locked
cargo build --release --locked --manifest-path rust/Cargo.toml --bin doh-proxy
```

产物：`rust/target/release/doh-proxy`（Windows 为 `doh-proxy.exe`）。

交叉编译 Linux：

```bash
rustup target add x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
cargo build --release --locked --target x86_64-unknown-linux-gnu --manifest-path rust/Cargo.toml
```

## 运行

```bash
# 纯 HTTP
./doh-proxy -listen :8080

# 只开 HTTPS：证书成对配置后，-listen 直接变 TLS
./doh-proxy -listen :8080 -tls-cert server.crt -tls-key server.key

# HTTP + HTTPS 双监听
./doh-proxy -listen :8080 -tls-listen :8444 -tls-cert server.crt -tls-key server.key

./doh-proxy -version
```

伪装页在编译时通过 `include_str!("../../index.html")` 复用仓库根目录文件，不需要运行时读取工作目录。

## 环境变量

| 变量 | 说明 | 默认 |
| --- | --- | --- |
| `LISTEN_ADDR` | HTTP 监听地址（也可用 `-listen`） | `:8080` |
| `TLS_LISTEN` | 额外 TLS 监听（也可用 `-tls-listen`） | 空 |
| `TLS_CERT` / `TLS_KEY` | 证书与私钥，必须成对配置 | 空 |
| `DOMAIN_MAPPINGS` | 覆盖映射表，JSON 结构与 Go 版一致 | 内置 6 家 |
| `ALLOWED_HOSTS` | 允许的 Host，逗号分隔 | 空 |
| `DEFAULT_UPSTREAM` | 裸路径默认上游 | `cloudflare` |
| `CACHE_TTL` | GET 应答的 `Cache-Control: max-age` | `0` |
| `HEALTH_PATH` / `METRICS_PATH` | 健康检查与指标路径 | 空 |
| `NODE_NAME` | 节点标识（如 `jp` / `kr`），用于多源站区分 | 空 |
| `MAX_INFLIGHT` | 全局在途请求上限 | `512` |
| `MAX_CONNS_PER_HOST` | 单上游并发连接上限 | `64` |
| `MAX_RPS` | 固定一秒窗口限速 | `0` |
| `READ_TIMEOUT_SEC` | 请求体读取超时 | `20` |
| `WRITE_TIMEOUT_SEC` | 兼容 Go 配置；当前由 HTTP 栈与上游 15 秒超时兜底 | `60` |
| `CACHE_MAX_TTL` | 单条缓存最长秒数，`0` 关闭 | `300` |
| `CACHE_ENTRIES` | LRU 条目上限，另有 64MiB 总字节上限 | `10000` |
| `CB_THRESHOLD` | 连续失败熔断阈值 | `5` |
| `CB_COOLDOWN_SEC` | 熔断冷却秒数 | `30` |
| `FAILOVER_CHAIN` | 故障转移顺序 | `cloudflare,google,adguard` |
| `UPSTREAM_CA_FILE` | 额外信任的 PEM CA，供私有上游/测试使用；bundle 内全部证书都会加入信任库 | 空 |
| `UPSTREAM_ALLOW_PRIVATE_REDIRECTS` | 仅测试使用：允许 HTTPS 重定向到私有地址（本地 mock）；生产必须保持关闭 | 关闭 |
| `VERBOSE` | `1` 时输出每请求日志 | 关闭 |

`MEM_LIMIT_MB` 为兼容 Go 配置保留；Rust 版建议通过 systemd cgroup 的 `MemoryMax` / `MemoryHigh` 实施硬/软内存护栏。

`/healthz` 返回 `ok <version>`；设置 `NODE_NAME` 后返回 `ok <version> node=<name>`，所有响应带 `X-Node: <name>`，`/metrics` 也会包含 `node` 字段。上游重定向默认只跟随 HTTPS 公网地址，禁止降级到明文或访问内网、本机、链路本地与元数据地址；`UPSTREAM_ALLOW_PRIVATE_REDIRECTS` 只应出现在测试环境。

## 测试

```bash
cargo test --manifest-path rust/Cargo.toml --locked
cargo clippy --manifest-path rust/Cargo.toml --all-targets -- -D warnings
```

单元测试覆盖 DNS 报文解析、缓存键、TTL 递减、LRU 字节预算、路由编译、Host 白名单和熔断状态。

压测方法与 Go 对照结果见 [`docs/performance.md`](../docs/performance.md)。
