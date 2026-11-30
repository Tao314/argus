# Argus Agent 一键安装（Windows，PowerShell，管理员）。
# 中心地址不写死、不内置默认域名：用 -Centre 参数，或环境变量
# ARGUS_CENTRE_URL；Agent ID / Token 用 -AgentId / -Token，或环境变量
# ARGUS_AGENT_ID / ARGUS_AGENT_TOKEN。
# 通过管道执行时（irm ... | iex）只能用环境变量传参：
#   $env:ARGUS_CENTRE_URL="https://你的域名"; $env:ARGUS_AGENT_ID="agt_..."; $env:ARGUS_AGENT_TOKEN="..."
#   irm https://你的域名/install.ps1 | iex
# 直接运行脚本文件时可用参数：
#   .\install.ps1 -Centre https://你的域名 -AgentId agt_... -Token ...
param(
    [string]$Centre = $env:ARGUS_CENTRE_URL,
    [string]$AgentId = $env:ARGUS_AGENT_ID,
    [string]$Token = $env:ARGUS_AGENT_TOKEN
)
$ErrorActionPreference = "Stop"
$Version = if ($env:ARGUS_VERSION) { $env:ARGUS_VERSION } else { "0.1.1" }
$ReleaseBase = "https://github.com/Tao314/argus/releases/download"

if (-not $Centre) { throw "缺少中心地址：请用 -Centre 参数或 ARGUS_CENTRE_URL 环境变量提供（不内置默认域名）。" }
if (-not $AgentId) { throw "缺少 AgentId：请用 -AgentId 参数或 ARGUS_AGENT_ID 环境变量提供。" }
if (-not $Token) { throw "缺少 Token：请用 -Token 参数或 ARGUS_AGENT_TOKEN 环境变量提供。" }
$Centre = $Centre.TrimEnd('/')

$IsAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $IsAdmin) { throw "请用管理员身份运行 PowerShell。" }

$Arch = switch ($env:PROCESSOR_ARCHITECTURE) {
    "AMD64" { "amd64" }
    "ARM64" { "arm64" }
    default { throw "不支持的架构 $env:PROCESSOR_ARCHITECTURE（仅 AMD64 / ARM64）。" }
}

$InstallDir = "C:\Program Files\ArgusAgent"
$DataDir = "C:\ProgramData\ArgusAgent"
New-Item -ItemType Directory -Force -Path $InstallDir, "$DataDir\spool" | Out-Null
$Bin = Join-Path $InstallDir "argus-agent.exe"
$TmpBin = Join-Path $env:TEMP "argus-agent.exe"

if ($env:ARGUS_AGENT_BINARY) {
    Write-Host "使用本地二进制 $($env:ARGUS_AGENT_BINARY)（测试模式）。"
    Copy-Item $env:ARGUS_AGENT_BINARY $TmpBin -Force
} else {
    $Url = "$ReleaseBase/v$Version/argus-agent-windows-$Arch.exe"
    Write-Host "下载 $Url ..."
    try { Invoke-WebRequest -Uri $Url -OutFile $TmpBin -UseBasicParsing }
    catch { throw "下载失败（v$Version 的二进制可能尚未发布到 GitHub Releases）。$_" }
    Write-Host "校验 SHA-256 ..."
    try { $Expected = (Invoke-WebRequest -Uri "$Url.sha256" -UseBasicParsing).Content.Trim().Split()[0] }
    catch { throw "拿不到校验文件 $Url.sha256，拒绝安装未经校验的二进制。" }
    $Actual = (Get-FileHash -Path $TmpBin -Algorithm SHA256).Hash.ToLower()
    if ($Actual -ne $Expected.ToLower()) { throw "SHA-256 校验失败。" }
}

Move-Item $TmpBin $Bin -Force
$config = @{
    centre_url = $Centre; agent_id = $AgentId; token = $Token
    sample_interval_sec = 10; report_interval_sec = 120
    spool_dir = "$DataDir\spool"; state_file = "$DataDir\state.json"
} | ConvertTo-Json
Set-Content -Path (Join-Path $InstallDir "config.json") -Value $config -Encoding UTF8

$ServiceName = "ArgusAgent"
if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
    Stop-Service -Name $ServiceName -Force -ErrorAction SilentlyContinue
    sc.exe delete $ServiceName | Out-Null
}
New-Service -Name $ServiceName -BinaryPathName "`"$Bin`" -config `"$InstallDir\config.json`"" `
    -DisplayName "Argus Agent" -StartupType Automatic | Out-Null
# Windows equivalent of systemd Restart=always: restart the service on
# any exit (including the exit code 0 an auto-upgrade uses on purpose),
# after 5 s, resetting the failure counter daily.
sc.exe failure $ServiceName reset= 86400 actions= restart/5000 | Out-Null
Start-Service -Name $ServiceName

Write-Host "验证一次上报成功（最多等 120 秒）..."
for ($i = 0; $i -lt 24; $i++) {
    Start-Sleep -Seconds 5
    try {
        # 只认本台机器的公开状态端点：/api/hosts/{id}/status 只返回本台的
        # last_report_at。旧写法拉全量 /api/hosts 再按 agent_id 过滤，
        # /api/hosts 现已要求登录，无鉴权会直接 401。
        $Status = Invoke-RestMethod -Uri "$Centre/api/hosts/$AgentId/status" -TimeoutSec 10
        if ($Status.last_report_at) { Write-Host "完成：Agent 已上线，中心端已收到上报。"; exit 0 }
    } catch { }
    if ((Get-Service -Name $ServiceName).Status -ne "Running") { throw "ArgusAgent 服务未运行。" }
}
throw "120 秒内未在中心端看到上报，请检查服务日志与中心地址 $Centre 是否可达。"
