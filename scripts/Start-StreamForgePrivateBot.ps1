<#
.SYNOPSIS
Starts the already-built StreamForge API for a private Telegram bot, with a pinned external YouTube extractor.
.DESCRIPTION
LocalTest is only for a trusted private chat and authorized media. It does not isolate outbound traffic.
VerifiedEgress is an operator attestation: first enforce and test the policy in docs/production-egress.md.
PreflightOnly verifies local files, configuration, media tools and the proxy TCP socket. It does not start
the server, open its database, fetch YouTube metadata, install tools, or compile anything.
#>
[CmdletBinding()]
param(
    [switch]$LocalTest,
    [switch]$VerifiedEgress,
    [switch]$PreflightOnly,
    [ValidateRange(1, 65535)]
    [int]$ApiPort = 8080,
    [Parameter(Mandatory)]
    [ValidateRange(1, 65535)]
    [int]$ProxyPort,
    [string]$DataDir,
    [string]$NodePath = (Join-Path $env:ProgramFiles 'nodejs\node.exe')
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($LocalTest.IsPresent -eq $VerifiedEgress.IsPresent) {
    throw 'Choose exactly one mode: -LocalTest for private testing, or -VerifiedEgress after enforcing and testing the production policy.'
}
if ($ProxyPort -eq 80 -or $ApiPort -eq $ProxyPort) {
    throw 'Use an explicit proxy port other than 80, distinct from the API port.'
}

$root = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '..')).FullName
if (-not $DataDir) {
    $local = [Environment]::GetFolderPath('LocalApplicationData')
    if (-not $local) { throw 'Set -DataDir to a private, short directory on a local drive.' }
    $DataDir = Join-Path $local 'StreamForge\private-bot'
}
if ($DataDir -notmatch '^[A-Za-z]:[\\/]') {
    throw 'Use an absolute -DataDir on a local drive, not a UNC, relative or device path.'
}
$DataDir = [IO.Path]::GetFullPath($DataDir)
if ($DataDir -notmatch '^[A-Za-z]:\\[^\\]' -or $DataDir.Length -gt 130) {
    throw 'Use a private, short -DataDir (at most 130 characters, not the drive root).'
}

function Require-LocalFile([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Required local file is missing: $Path"
    }
    $item = Get-Item -LiteralPath $Path
    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Use a regular file, not a reparse point: $Path"
    }
    return $item.FullName
}

function Test-LoopbackPort([int]$Port) {
    $client = [Net.Sockets.TcpClient]::new()
    try {
        $task = $client.ConnectAsync([Net.IPAddress]::Loopback, $Port)
        return $task.Wait(3000) -and $client.Connected
    } catch {
        return $false
    } finally {
        $client.Dispose()
    }
}

$binary = Require-LocalFile (Join-Path $root 'target\release\streamforge.exe')
$config = Require-LocalFile (Join-Path $root 'config\streamforge.private-bot.toml')
$yt = Require-LocalFile (Join-Path $root '.tools\yt-dlp-2026.12.12\yt-dlp.exe')
$pin = '4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6'
if ($NodePath -notmatch '^[A-Za-z]:[\\/]') { throw 'Use an absolute -NodePath on a local drive.' }
$node = Require-LocalFile $NodePath
$ffmpeg = Require-LocalFile (Join-Path $root '.tools\ffmpeg\ffmpeg.exe')
$ffprobe = Require-LocalFile (Join-Path $root '.tools\ffmpeg\ffprobe.exe')
if ((Get-FileHash -LiteralPath $yt -Algorithm SHA256).Hash -ine $pin) {
    throw 'The local yt-dlp executable does not match the pinned SHA256. No download or fallback attempted.'
}
if (-not (Test-LoopbackPort $ProxyPort)) {
    throw "No TCP listener at 127.0.0.1:$ProxyPort. Start the intended local HTTP CONNECT proxy; no direct fallback attempted."
}
if ($LocalTest) {
    Write-Warning 'Private local test only. A listening proxy does not isolate outbound network access.'
}

$keyName = 'STREAMFORGE_API_KEY'
$overrides = @{
    STREAMFORGE_BIND = "127.0.0.1:$ApiPort"
    STREAMFORGE_DATA_DIR = $DataDir
    STREAMFORGE_FFMPEG = $ffmpeg
    STREAMFORGE_FFPROBE = $ffprobe
    STREAMFORGE_EGRESS = 'proxy'
    STREAMFORGE_HTTP_PROXY = "http://127.0.0.1:$ProxyPort"
    STREAMFORGE_YOUTUBE_BACKEND = 'external'
    STREAMFORGE_YOUTUBE_EXECUTABLE = $yt
    STREAMFORGE_YOUTUBE_SHA256 = $pin
    STREAMFORGE_YOUTUBE_NODE = $node
    STREAMFORGE_YOUTUBE_TRUSTED_EGRESS = 'true'
    RUST_LOG = 'info'
}
$saved = @{}
foreach ($name in (@($overrides.Keys) + $keyName)) {
    $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}

try {
    foreach ($name in $overrides.Keys) {
        [Environment]::SetEnvironmentVariable($name, $overrides[$name], 'Process')
    }

    # The local doctor does not need the key; do not pass it on to media-tool probes.
    [Environment]::SetEnvironmentVariable($keyName, $null, 'Process')
    & $binary --config $config doctor
    if ($LASTEXITCODE -ne 0) { throw "StreamForge local preflight failed (exit $LASTEXITCODE)." }
    if ($PreflightOnly) {
        Write-Host "Preflight passed. Proxy TCP is reachable; this does not verify CONNECT or egress isolation."
        return
    }

    if (Test-LoopbackPort $ApiPort) {
        throw "Port $ApiPort is already in use at 127.0.0.1. Stop your old server or choose -ApiPort."
    }
    $key = $saved[$keyName]
    if (-not $key) {
        $secret = Read-Host 'Private StreamForge API key (16-256 visible ASCII characters)' -AsSecureString
        $bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secret)
        try { $key = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr) }
        finally {
            [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr)
            $secret.Dispose()
        }
    }
    if ($key -cnotmatch '\A[!-~]{16,256}\z') {
        throw 'The private StreamForge API key must be 16-256 visible ASCII characters.'
    }
    [Environment]::SetEnvironmentVariable($keyName, $key, 'Process')
    $key = $null
    Write-Host "Starting private StreamForge API at http://127.0.0.1:$ApiPort. Use the same key in the bot window. Ctrl+C to stop."
    & $binary --config $config serve
    if ($LASTEXITCODE -ne 0) { throw "StreamForge failed to serve (exit $LASTEXITCODE)." }
} finally {
    foreach ($name in $saved.Keys) {
        [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process')
    }
    $saved.Clear()
    $key = $null
}
