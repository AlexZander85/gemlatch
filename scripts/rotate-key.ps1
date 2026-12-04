#requires -Version 5.1
[CmdletBinding()]
param(
    [string]$Workspace = $env:GEMINI_MCP_WORKSPACE,
    [int]$Port = 3006,
    [ValidateSet('', 'cloudflared', 'ngrok', 'auto')]
    [string]$Tunnel = '',
    [string]$NgrokDomain = '',
    [ValidateSet('auto', 'http2', 'quic')]
    [string]$TunnelProtocol = 'auto',
    [switch]$AllowPartialPrecheck,
    [switch]$RedactUrl
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$lastWorkspaceFile = Join-Path $repoRoot '.runtime\last-workspace.txt'
$stateFile = Join-Path $repoRoot '.runtime\processes.json'
$mutex = New-Object System.Threading.Mutex($false, 'Local\GemLatchGateway')
$locked = $false

try {
    try { $locked = $mutex.WaitOne(1000) }
    catch [System.Threading.AbandonedMutexException] { $locked = $true }
    if (-not $locked) { throw 'Another gateway operation is running. Try again when it finishes.' }

    if ([string]::IsNullOrWhiteSpace($Workspace) -and (Test-Path -LiteralPath $lastWorkspaceFile -PathType Leaf)) {
        $Workspace = [IO.File]::ReadAllText($lastWorkspaceFile).Trim()
    }
    if ([string]::IsNullOrWhiteSpace($Workspace)) {
        throw 'Specify -Workspace <path> or run .\scripts\start.ps1 first so last-workspace.txt is recorded.'
    }

    if ([string]::IsNullOrWhiteSpace($Tunnel) -and (Test-Path -LiteralPath $stateFile -PathType Leaf)) {
        try {
            $prevState = Get-Content -LiteralPath $stateFile -Raw | ConvertFrom-Json
            if ($null -ne $prevState.Tunnel) {
                if ($prevState.Tunnel.PSObject.Properties['Provider'] -and
                    $prevState.Tunnel.Provider -in @('cloudflared', 'ngrok', 'auto')) {
                    $Tunnel = [string]$prevState.Tunnel.Provider
                }
                if ([string]::IsNullOrWhiteSpace($NgrokDomain) -and
                    $prevState.Tunnel.PSObject.Properties['Domain'] -and
                    -not [string]::IsNullOrWhiteSpace([string]$prevState.Tunnel.Domain)) {
                    $NgrokDomain = [string]$prevState.Tunnel.Domain
                }
            }
        } catch { }
    }
    if ([string]::IsNullOrWhiteSpace($Tunnel)) { $Tunnel = 'cloudflared' }

    & (Join-Path $PSScriptRoot 'stop.ps1') -Port $Port
    Write-Host 'Previous route stopped. Rotating the 256-bit key and starting a new tunnel...' -ForegroundColor Cyan
    $startArgs = @{
        Workspace            = $Workspace
        Port                 = $Port
        Tunnel               = $Tunnel
        TunnelProtocol       = $TunnelProtocol
        AllowPartialPrecheck = $AllowPartialPrecheck
        RotateKey            = $true
        RedactUrl            = $RedactUrl
    }
    if (-not [string]::IsNullOrWhiteSpace($NgrokDomain)) {
        $startArgs['NgrokDomain'] = $NgrokDomain
    }
    & (Join-Path $PSScriptRoot 'start.ps1') @startArgs
} finally {
    if ($locked) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}
