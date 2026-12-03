# syntax=docker/dockerfile:1
# Rust 版 DoH 代理容器镜像：多阶段构建，最终镜像基于 alpine（含 CA 证书以访问 https 上游）
FROM rust:1-alpine AS build
ARG VERSION=dev
ENV VERSION=${VERSION}
RUN apk add --no-cache musl-dev
WORKDIR /src/rust
COPY rust/ ./
# server.rs 通过 include_str! 复用仓库根目录的伪装页
COPY index.html ../index.html
RUN cargo build --release --locked --bin doh-proxy

FROM alpine:3.20
RUN apk add --no-cache ca-certificates
COPY --from=build /src/rust/target/release/doh-proxy /usr/local/bin/doh-proxy

# 非 root 运行
USER 65534:65534

# 运行配置全部走环境变量（与 rust/README.md 一致）
ENV LISTEN_ADDR=:8080 \
	HEALTH_PATH=/healthz \
	METRICS_PATH=/metrics \
	DEFAULT_UPSTREAM=cloudflare \
	CACHE_TTL=30

EXPOSE 8080 8444
ENTRYPOINT ["/usr/local/bin/doh-proxy"]

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
	CMD wget -qO- http://127.0.0.1:8080/healthz >/dev/null 2>&1 || exit 1
