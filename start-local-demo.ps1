<#
.SYNOPSIS
    一键启动 PrismDesk 本地全链路演示（信令/中继服 + Windows 原画被控端 + 4:4:4 客户端）
.EXAMPLE
    .\start-local-demo.ps1
    .\start-local-demo.ps1 -Codec lossless
    .\start-local-demo.ps1 -ForceRelay
#>
param(
    [ValidateSet("hevc444", "h264444", "lossless")]
    [string]$Codec = "hevc444",
    [switch]$ForceRelay,
    [switch]$TestPattern,
    [switch]$ViewOnly
)

$ErrorActionPreference = "Stop"
$binDir = Join-Path $PSScriptRoot "target\release"
if (-not (Test-Path (Join-Path $binDir "prism-server.exe"))) {
    $binDir = Join-Path $PSScriptRoot "target\debug"
}

$serverExe = Join-Path $binDir "prism-server.exe"
$hostExe = Join-Path $binDir "prism-host.exe"
$clientExe = Join-Path $binDir "PrismDesk.exe"

if (-not (Test-Path $serverExe) -or -not (Test-Path $hostExe) -or -not (Test-Path $clientExe)) {
    Write-Error "未找到编译产物，请先运行: cargo build --release --workspace"
    exit 1
}

$peerId = "123456789"
$password = "prism-444"

Write-Host "[1/3] 启动公网信令/中继服 (127.0.0.1:19444)..." -ForegroundColor Cyan
$srvProc = Start-Process -FilePath $serverExe -ArgumentList "--bind 127.0.0.1:19444" -PassThru

Start-Sleep -Milliseconds 400

$hostArgs = @("--server", "127.0.0.1:19444", "--id", $peerId, "--password", $password)
if ($TestPattern) { $hostArgs += "--test-pattern" }
if ($ViewOnly) { $hostArgs += "--view-only" }

Write-Host "[2/3] 启动 Windows 原画被控端 (ID: 123 456 789, 密码: $password)..." -ForegroundColor Cyan
$hostProc = Start-Process -FilePath $hostExe -ArgumentList $hostArgs -PassThru

Start-Sleep -Milliseconds 600

$clientArgs = @(
    "--server", "127.0.0.1:19444",
    "--id", $peerId,
    "--password", $password,
    "--codec", $Codec,
    "--auto-connect"
)
if ($ForceRelay) { $clientArgs += "--force-relay" }

Write-Host "[3/3] 启动跨平台 4:4:4 主控客户端..." -ForegroundColor Green
try {
    & $clientExe @clientArgs
} finally {
    Write-Host "正在停止本地演示进程..." -ForegroundColor Yellow
    if ($hostProc -and -not $hostProc.HasExited) { Stop-Process -Id $hostProc.Id -Force }
    if ($srvProc -and -not $srvProc.HasExited) { Stop-Process -Id $srvProc.Id -Force }
}
