#requires -Version 5.1
[CmdletBinding()]
param(
    [int]$CdpPort = 9222,
    [string]$ProfileDir = (Join-Path $env:LOCALAPPDATA 'gemlatch-chrome-profile'),
    [string]$Url = 'https://gemini.google.com/app',
    [string]$ChromePath = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$cdpUrl = "http://127.0.0.1:$CdpPort/json/version"

try {
    $existing = Invoke-RestMethod -Uri $cdpUrl -TimeoutSec 1 -Proxy $null
    if ($null -ne $existing) {
        Write-Host "CDP Chrome is already running on 127.0.0.1:$CdpPort." -ForegroundColor Green
        exit 0
    }
} catch { }

$resolvedChrome = $null
if (-not [string]::IsNullOrWhiteSpace($ChromePath)) {
    if (-not (Test-Path -LiteralPath $ChromePath -PathType Leaf)) {
        throw "Specified -ChromePath does not exist: $ChromePath"
    }
    $resolvedChrome = (Resolve-Path -LiteralPath $ChromePath -ErrorAction Stop).ProviderPath
} else {
    $candidates = @(
        (Join-Path $env:ProgramFiles 'Google\Chrome\Application\chrome.exe'),
        (Join-Path ${env:ProgramFiles(x86)} 'Google\Chrome\Application\chrome.exe'),
        (Join-Path $env:LOCALAPPDATA 'Google\Chrome\Application\chrome.exe')
    ) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            $resolvedChrome = $candidate
            break
        }
    }
}

if ([string]::IsNullOrWhiteSpace($resolvedChrome)) {
    throw ("chrome.exe was not found in standard paths (ProgramFiles, ProgramFiles(x86), LOCALAPPDATA).`n" +
        'Pass -ChromePath "<full-path-to-chrome.exe>" and retry.')
}

if (-not (Test-Path -LiteralPath $ProfileDir -PathType Container)) {
    New-Item -ItemType Directory -Path $ProfileDir -Force | Out-Null
}

$chromeArgs = @(
    "--remote-debugging-port=$CdpPort",
    ('--user-data-dir="{0}"' -f $ProfileDir),
    ('"{0}"' -f $Url)
)

Write-Host "Starting Chrome with CDP on 127.0.0.1:$CdpPort..." -ForegroundColor Cyan
Start-Process -FilePath $resolvedChrome -ArgumentList $chromeArgs | Out-Null

$timer = [Diagnostics.Stopwatch]::StartNew()
$ready = $false
while ($timer.Elapsed.TotalSeconds -lt 8) {
    try {
        $version = Invoke-RestMethod -Uri $cdpUrl -TimeoutSec 1 -Proxy $null
        if ($null -ne $version) {
            $ready = $true
            break
        }
    } catch { }
    Start-Sleep -Milliseconds 200
}

if (-not $ready) {
    throw "Chrome CDP did not become ready on 127.0.0.1:$CdpPort within 8 seconds."
}

Write-Host "CDP Chrome ready on 127.0.0.1:$CdpPort (profile: $ProfileDir)." -ForegroundColor Green
Write-Host 'Next steps:' -ForegroundColor Cyan
Write-Host '  1. Sign in to your personal Google account in that Chrome window and set UI language to English (US).'
Write-Host "  2. Run: .\gemlatch.exe doctor --cdp-port $CdpPort"
