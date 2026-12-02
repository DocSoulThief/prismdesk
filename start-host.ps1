<#
.SYNOPSIS
    在 Windows 被控端一键启动 PrismDesk（支持局域网直连 Mac 测试，或连接公网 prism-server）
.EXAMPLE
    .\start-host.ps1                                 # 本地/局域网直连模式 + 自动放行防火墙
    .\start-host.ps1 -Server 1.2.3.4:19444           # 公网信令/中继模式
    .\start-host.ps1 -WithLocalServer                # 同时在本机启动信令/中继服，测试完整 P2P/中继流程
#>
param(
    [string]$Server = "",
    [string]$PeerId = "123456789",
    [string]$Password = "prism-444",
    [switch]$WithLocalServer,
    [switch]$OpenFirewall
)

$ErrorActionPreference = "Stop"
$binDir = Join-Path $PSScriptRoot "target\release"
$hostExe = Join-Path $binDir "prism-host.exe"
$srvExe = Join-Path $binDir "prism-server.exe"

if (-not (Test-Path $hostExe)) {
    Write-Error "未找到 $hostExe，请先运行: cargo build --release --workspace"
    exit 1
}

if ($OpenFirewall) {
    Write-Host "正在放行 Windows 防火墙 UDP 19444-19445 端口..." -ForegroundColor Cyan
    New-NetFirewallRule -DisplayName "PrismDesk UDP" -Direction Inbound -Protocol UDP -LocalPort 19444-19445 -Action Allow -ErrorAction SilentlyContinue | Out-Null
}

$srvProc = $null
if ($WithLocalServer) {
    Write-Host "启动信令/中继服务器 0.0.0.0:19444 ..." -ForegroundColor Cyan
    $srvProc = Start-Process -FilePath $srvExe -ArgumentList "--bind 0.0.0.0:19444" -PassThru
    Start-Sleep -Milliseconds 300
    if (-not $Server) {
        $Server = "127.0.0.1:19444"
    }
}

$argsList = @("--bind", "0.0.0.0:19445", "--id", $PeerId, "--password", $Password)
if ($Server) {
    $argsList += @("--server", $Server)
}

Write-Host "正在启动 Windows 4:4:4 原画被控端..." -ForegroundColor Green
try {
    & $hostExe @argsList
} finally {
    if ($srvProc -and -not $srvProc.HasExited) {
        Stop-Process -Id $srvProc.Id -Force
    }
}
