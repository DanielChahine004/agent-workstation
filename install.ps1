# Install `job` on Windows: it runs in WSL, so this checks that WSL is installed, then runs install.sh in the default WSL distribution.
#   irm https://github.com/DanielChahine004/agent-workstation/releases/latest/download/install.ps1 | iex
# Options (environment variables, so they work through `| iex`):
#   JOB_DRY_RUN=1      print what would run, run nothing  (or: .\install.ps1 -DryRun)
#   JOB_RELEASE_URL    folder install.sh and the binaries are downloaded from (default: the latest GitHub release)
param([switch]$DryRun)
$ErrorActionPreference = 'Stop'
if ($env:JOB_DRY_RUN) { $DryRun = $true }

# release.yml writes the repository that publishes the release into the next line, so the install.ps1 of a fork installs the fork's builds
$defaultRepo = 'DanielChahine004/agent-workstation'
$base = if ($env:JOB_RELEASE_URL) { $env:JOB_RELEASE_URL } else { "https://github.com/$defaultRepo/releases/latest/download" }
if ($base -notmatch '^https?://[A-Za-z0-9._~:/@%+=,-]+$') { throw "install.ps1: JOB_RELEASE_URL has characters that are not allowed: $base" }

# wsl.exe writes UTF-16: read it as such, and drop the NUL characters of a mis-decoded line
$wsl = Get-Command wsl.exe -ErrorAction SilentlyContinue
$distros = @()
if ($wsl) {
    $old = [Console]::OutputEncoding
    [Console]::OutputEncoding = [System.Text.Encoding]::Unicode
    try { $distros = @(& wsl.exe -l -q 2>$null | ForEach-Object { ($_ -replace "`0", '').Trim() } | Where-Object { $_ }) } finally { [Console]::OutputEncoding = $old }
}
if (-not $wsl -or $distros.Count -eq 0) {
    Write-Host 'WSL (Windows Subsystem for Linux) is not installed, and `job` runs in it. Run this one command in an administrator PowerShell, restart, and run this install line again:'
    Write-Host ''
    Write-Host '    wsl --install'
    exit 1
}

# `job install` asks its questions on a terminal; the script itself comes through a pipe
$line = "curl -fsSL '$base/install.sh' | JOB_RELEASE_URL='$base' sh"
if ($DryRun) {
    Write-Host "dry-run: WSL is installed (default distribution first of: $($distros -join ', '))"
    Write-Host "dry-run: would run: wsl.exe -- sh -c `"$line`""
    exit 0
}
& wsl.exe -- sh -c $line
if ($LASTEXITCODE -ne 0) { Write-Host "install.ps1: the install in WSL failed (exit $LASTEXITCODE)"; exit $LASTEXITCODE }
