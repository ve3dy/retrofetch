# Retrofetch installer for Windows (PowerShell 5.1+ and PowerShell 7+).
# Usage:
#   irm https://raw.githubusercontent.com/ve3dy/retrofetch/master/install.ps1 | iex
#
# Environment variables:
#   RETROFETCH_VERSION      Pin a release tag (e.g. v0.2.0). Defaults to latest.
#   RETROFETCH_INSTALL_DIR  Install directory (default: %LOCALAPPDATA%\Retrofetch).

param(
    [string]$Version = $env:RETROFETCH_VERSION,
    [string]$InstallDir = $env:RETROFETCH_INSTALL_DIR,
    [switch]$Uninstall
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Repo = 've3dy/retrofetch'
if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    $InstallDir = Join-Path $env:LOCALAPPDATA 'Retrofetch'
}

function Remove-FromUserPath {
    param([string]$Dir)
    $norm = $Dir.TrimEnd('\')
    $current = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ([string]::IsNullOrWhiteSpace($current)) { return }
    $parts = @($current -split ';' | Where-Object {
        -not [string]::IsNullOrWhiteSpace($_) -and ($_.TrimEnd('\') -ine $norm)
    })
    [Environment]::SetEnvironmentVariable('Path', ($parts -join ';'), 'User')
}

function Add-ToUserPath {
    param([string]$Dir)
    $norm = $Dir.TrimEnd('\')
    $current = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = @()
    if (-not [string]::IsNullOrWhiteSpace($current)) {
        $entries = @($current -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    }
    $exists = $false
    foreach ($entry in $entries) {
        if ($entry.TrimEnd('\') -ieq $norm) {
            $exists = $true
            break
        }
    }
    if (-not $exists) {
        $updated = if ($entries.Count -gt 0) { ($entries + $Dir) -join ';' } else { $Dir }
        [Environment]::SetEnvironmentVariable('Path', $updated, 'User')
    }
    $sessionEntries = @(($env:Path -split ';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    $inSession = $false
    foreach ($entry in $sessionEntries) {
        if ($entry.TrimEnd('\') -ieq $norm) {
            $inSession = $true
            break
        }
    }
    if (-not $inSession) {
        $env:Path = "$Dir;$env:Path"
    }
}

function Resolve-LatestTag {
    $latestUrl = "https://github.com/$Repo/releases/latest"
    try {
        $req = [System.Net.HttpWebRequest]::Create($latestUrl)
        $req.Method = 'HEAD'
        $req.AllowAutoRedirect = $false
        $req.UserAgent = 'retrofetch-installer'
        $resp = $req.GetResponse()
        try {
            $loc = $resp.Headers['Location']
            if ($loc -and $loc -match '/tag/([^/\s]+)$') {
                return $Matches[1]
            }
        } finally {
            $resp.Close()
        }
    } catch [System.Net.WebException] {
        $resp = $_.Exception.Response
        if ($resp -ne $null) {
            $loc = $resp.Headers['Location']
            $resp.Close()
            if ($loc -and $loc -match '/tag/([^/\s]+)$') {
                return $Matches[1]
            }
        }
    }

    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ 'User-Agent' = 'retrofetch-installer' }
    if (-not $release.tag_name) {
        throw "Could not resolve latest Retrofetch release tag."
    }
    return [string]$release.tag_name
}

if ($Uninstall) {
    Remove-FromUserPath -Dir $InstallDir
    if (Test-Path -LiteralPath $InstallDir) {
        Remove-Item -LiteralPath $InstallDir -Recurse -Force
        Write-Host "Removed $InstallDir"
    }
    Write-Host "Retrofetch uninstalled. Your ROMs, BIOS, and config files outside $InstallDir were not touched."
    return
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    Write-Host "Checking latest Retrofetch release..."
    $Tag = Resolve-LatestTag
} else {
    $Tag = if ($Version.StartsWith('v')) { $Version } else { "v$Version" }
}

if ($Tag -notmatch '^v[0-9A-Za-z._-]+$') {
    throw "Invalid release tag: $Tag"
}

$Target = 'windows-x86_64'
$Asset = "retrofetch-$Tag-$Target.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Tag"

$TmpDir = Join-Path ([IO.Path]::GetTempPath()) ("retrofetch-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    $ZipPath = Join-Path $TmpDir $Asset
    $SumsPath = Join-Path $TmpDir 'SHA256SUMS.txt'

    Write-Host "Downloading Retrofetch $Tag ($Target)..."
    Invoke-WebRequest -Uri "$BaseUrl/$Asset" -OutFile $ZipPath -UseBasicParsing

    Write-Host "Verifying SHA-256 checksum..."
    Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath -UseBasicParsing

    $ExpectedSha = $null
    foreach ($line in (Get-Content -LiteralPath $SumsPath)) {
        if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
            if ($Matches[2] -eq $Asset) {
                $ExpectedSha = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $ExpectedSha) {
        throw "Checksum entry for $Asset not found in SHA256SUMS.txt."
    }

    $ActualSha = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualSha -ne $ExpectedSha) {
        throw "Checksum mismatch for $Asset (expected $ExpectedSha, got $ActualSha)."
    }

    $ExtractDir = Join-Path $TmpDir 'extract'
    Expand-Archive -LiteralPath $ZipPath -DestinationPath $ExtractDir -Force

    $StageDir = Join-Path $ExtractDir "retrofetch-$Tag-$Target"
    $ExeSrc = Join-Path $StageDir 'retrofetch.exe'
    if (-not (Test-Path -LiteralPath $ExeSrc)) {
        throw "Unexpected archive layout: missing retrofetch.exe."
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $ExistingDats = Join-Path $InstallDir 'dats'
    if (Test-Path -LiteralPath $ExistingDats) {
        Remove-Item -LiteralPath $ExistingDats -Recurse -Force
    }
    Copy-Item -Path (Join-Path $StageDir '*') -Destination $InstallDir -Recurse -Force

    Add-ToUserPath -Dir $InstallDir

    $ExeDest = Join-Path $InstallDir 'retrofetch.exe'
    $InstalledVer = (& $ExeDest --version 2>$null)
    $DisplayVer = if ($InstalledVer) { [string]$InstalledVer } else { "Retrofetch $Tag" }
    Write-Host ""
    Write-Host "Installed $DisplayVer to $ExeDest"
    Write-Host "Added $InstallDir to your user PATH."
    Write-Host "Run 'retrofetch' to launch the TUI (or open a new terminal if another window is open)."
} finally {
    if (Test-Path -LiteralPath $TmpDir) {
        Remove-Item -LiteralPath $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
