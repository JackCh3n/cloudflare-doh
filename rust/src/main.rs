mod cache;
mod config;
mod dns;
mod server;
mod upstream;

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{bail, Context, Result};
use axum_server::{Handle, Server};

use crate::{config::Config, server::router};

pub fn version() -> &'static str {
    option_env!("VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn parse_listen(value: &str) -> Result<SocketAddr> {
    let normalized = if value.starts_with(':') {
        format!("0.0.0.0{value}")
    } else {
        value.to_owned()
    };
    normalized
        .parse()
        .context("监听地址必须是 ip:port 或 :port")
}

fn parse_args() -> Result<Options> {
    let mut options = Options {
        listen: env_or("LISTEN_ADDR", ":8080"),
        tls_listen: std::env::var("TLS_LISTEN").unwrap_or_default(),
        tls_cert: std::env::var("TLS_CERT").ok().map(PathBuf::from),
        tls_key: std::env::var("TLS_KEY").ok().map(PathBuf::from),
        show_version: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-listen" | "--listen" => options.listen = args.next().context("缺少监听地址")?,
            "-tls-listen" | "--tls-listen" => {
                options.tls_listen = args.next().context("缺少 TLS 监听地址")?
            }
            "-tls-cert" | "--tls-cert" => {
                options.tls_cert = Some(PathBuf::from(args.next().context("缺少证书路径")?))
            }
            "-tls-key" | "--tls-key" => {
                options.tls_key = Some(PathBuf::from(args.next().context("缺少私钥路径")?))
            }
            "-version" | "--version" => options.show_version = true,
            "-h" | "--help" => {
                println!("doh-proxy {}\n\n用法: doh-proxy [选项]\n  -listen :8080\n  -tls-listen :8444\n  -tls-cert <crt> -tls-key <key>\n  -version", version());
                std::process::exit(0);
            }
            _ => bail!("未知参数: {arg}"),
        }
    }
    Ok(options)
}

struct Options {
    listen: String,
    tls_listen: String,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    show_version: bool,
}

/// 等待退出信号：SIGTERM（systemd stop/restart）或 Ctrl-C。
/// 只监听 Ctrl-C 时，systemd 停止服务会直接 SIGTERM 杀掉进程，在途请求被截断。
async fn wait_for_shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();

    let options = parse_args()?;
    if options.show_version {
        println!("doh-proxy {}", version());
        return Ok(());
    }
    let cert = options.tls_cert;
    let key = options.tls_key;
    if cert.is_some() != key.is_some() {
        bail!("TLS_CERT 与 TLS_KEY 必须成对配置");
    }

    let config = Config::from_env()?;
    let state = server::AppState::new(config)?;
    let app = router(state);
    let listen = parse_listen(&options.listen)?;
    let tls_listen: Option<SocketAddr> = if options.tls_listen.is_empty() {
        None
    } else {
        Some(parse_listen(&options.tls_listen)?)
    };

    let mut tasks = tokio::task::JoinSet::new();
    let mut handles = Vec::new();
    if let (Some(cert), Some(key)) = (cert, key) {
        if let Some(tls_listen) = tls_listen {
            let http_handle = Handle::new();
            let http_server = Server::bind(listen)
                .handle(http_handle.clone())
                .serve(app.clone().into_make_service());
            handles.push(http_handle);
            tasks.spawn(http_server);

            let tls_handle = Handle::new();
            let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
                .await
                .context("加载 TLS 证书失败")?;
            let tls_server = axum_server::tls_rustls::bind_rustls(tls_listen, tls_config)
                .handle(tls_handle.clone())
                .serve(app.into_make_service());
            handles.push(tls_handle);
            tasks.spawn(tls_server);
            tracing::info!(http = %listen, https = %tls_listen, "doh-proxy 启动");
        } else {
            let tls_handle = Handle::new();
            let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
                .await
                .context("加载 TLS 证书失败")?;
            let tls_server = axum_server::tls_rustls::bind_rustls(listen, tls_config)
                .handle(tls_handle.clone())
                .serve(app.into_make_service());
            handles.push(tls_handle);
            tasks.spawn(tls_server);
            tracing::info!(https = %listen, "doh-proxy 启动");
        }
    } else if tls_listen.is_some() {
        bail!("配置 TLS_LISTEN 时必须同时提供 TLS_CERT 与 TLS_KEY");
    } else {
        let handle = Handle::new();
        let server = Server::bind(listen)
            .handle(handle.clone())
            .serve(app.into_make_service());
        handles.push(handle);
        tasks.spawn(server);
        tracing::info!(http = %listen, "doh-proxy 启动");
    }

    tokio::select! {
        result = wait_for_shutdown() => {
            result?;
            tracing::info!("收到退出信号");
        }
        result = async {
            while let Some(result) = tasks.join_next().await {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        return Err(anyhow::anyhow!("服务器任务失败: {error}"));
                    }
                    Err(error) => {
                        return Err(anyhow::anyhow!("服务器任务异常: {error}"));
                    }
                }
            }
            Ok::<(), anyhow::Error>(())
        } => {
            result?;
        }
    }
    for handle in &handles {
        // shutdown() 是硬关闭，会截断在途请求；graceful_shutdown 先停止接收新连接再排空
        handle.graceful_shutdown(None);
    }
    while let Some(result) = tasks.join_next().await {
        if let Ok(Err(error)) = result {
            tracing::error!(%error, "服务器任务退出异常");
        }
    }
    // 给连接排空留出短暂窗口，避免优雅退出时立即截断在途响应。
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}
