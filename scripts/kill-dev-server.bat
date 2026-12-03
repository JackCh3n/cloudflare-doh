@echo off
chcp 65001 >nul
setlocal
rem kill-dev-server.bat - 结束 Rust 自建服务器占用端口
set "PORT=%~1"
if "%PORT%"=="" set "PORT=8080"
for /f "tokens=5" %%I in ('netstat -ano ^| findstr /r /c:"LISTENING" ^| findstr /c:":%PORT% "') do (
    echo [kill] 端口 %PORT% 被进程 %%I 占用，正在结束...
    taskkill /F /PID %%I >nul 2>&1
)
endlocal
