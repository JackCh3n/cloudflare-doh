@echo off
chcp 65001 >nul
setlocal
rem dev-server.bat - 编译并启动 Rust 自建服务器
set "PORT=%~1"
if "%PORT%"=="" set "PORT=8080"
cd /d "%~dp0.."
call "%~dp0kill-dev-server.bat" %PORT%
cargo build --release --locked --manifest-path rust/Cargo.toml --bin doh-proxy
if errorlevel 1 exit /b 1
set "HEALTH_PATH=/healthz"
set "METRICS_PATH=/metrics"
start "cloudflare-doh-rust" cmd /c "rust\target\release\doh-proxy.exe -listen :%PORT%"
timeout /t 2 /nobreak >nul
start "" "http://127.0.0.1:%PORT%/healthz"
endlocal
