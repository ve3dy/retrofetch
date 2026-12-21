# Retrofetch uninstaller for Windows (PowerShell 5.1+ and PowerShell 7+).
# Usage:
#   irm https://raw.githubusercontent.com/ve3dy/retrofetch/master/uninstall.ps1 | iex
#
# Environment variables:
#   RETROFETCH_INSTALL_DIR  Install directory (default: %LOCALAPPDATA%\Retrofetch).

param(
    [string]$InstallDir = $env:RETROFETCH_INSTALL_DIR
)

$ErrorActionPreference = 'Stop'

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

Remove-FromUserPath -Dir $InstallDir

if (Test-Path -LiteralPath $InstallDir) {
    Remove-Item -LiteralPath $InstallDir -Recurse -Force
    Write-Host "Removed $InstallDir"
    Write-Host "Retrofetch uninstalled. Your ROMs, BIOS, and config files outside $InstallDir were not touched."
} else {
    Write-Host "Retrofetch was not found in $InstallDir."
}
