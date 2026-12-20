# Install `job` on Windows: it runs in WSL, so this checks that WSL is installed, then runs install.sh in the default WSL distribution.
#   irm https://github.com/DanielChahine004/agent-workstation/releases/latest/download/install.ps1 | iex
# Install-Workstation.cmd (the double-click download) runs this with JOB_CLICK=1: a missing WSL is then installed after an
# administrator prompt, instead of printing the command to type.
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
    if ($env:JOB_CLICK -and -not $DryRun) {
        # the double-click install: turn WSL on with one administrator prompt instead of a typed command
        Write-Host 'WSL (Windows Subsystem for Linux) is not installed, and the workstation runs in it.'
        Write-Host 'Windows now asks for administrator permission to install it (Yes), then needs a restart.'
        $p = Start-Process -FilePath 'wsl.exe' -ArgumentList '--install' -Verb RunAs -Wait -PassThru
        if ($p.ExitCode -ne 0) { Write-Host "install.ps1: wsl --install failed (exit $($p.ExitCode)); nothing else was changed."; exit 1 }
        Write-Host ''
        Write-Host 'WSL is installed. Restart the computer. Ubuntu then opens once and asks for a user name and password of your choice.'
        Write-Host 'After that, double-click Install-Workstation again.'
        exit 0
    }
    Write-Host 'WSL (Windows Subsystem for Linux) is not installed, and `job` runs in it. Run this one command in an administrator PowerShell, restart, and run this install line again:'
    Write-Host ''
    Write-Host '    wsl --install'
    exit 1
}

# the dashboard is opened from Windows below (`--no-open`: WSL may have no browser opener)
$line = "curl -fsSL '$base/install.sh' | JOB_RELEASE_URL='$base' sh -s -- --no-open"
# WSL stops a distribution once no Windows program is attached to it, which would stop the dashboard with it; a hidden
# `sleep infinity` started now and at each sign-in (a shortcut in the Startup folder) keeps it running
$keep = Join-Path ([Environment]::GetFolderPath('Startup')) 'Agent workstation (keeps WSL running).lnk'
$conhost = Join-Path $env:SystemRoot 'System32\conhost.exe'
$keepArgs = '--headless wsl.exe --exec sleep infinity'
if ($DryRun) {
    Write-Host "dry-run: WSL is installed (default distribution first of: $($distros -join ', '))"
    Write-Host "dry-run: would run: wsl.exe -- sh -c `"$line`""
    Write-Host "dry-run: would write the shortcut $keep ($conhost $keepArgs), start it, and open the dashboard address the install prints"
    exit 0
}
$printed = New-Object System.Collections.Generic.List[string]
& wsl.exe -- sh -c $line 2>&1 | ForEach-Object { $t = "$_"; Write-Host $t; $printed.Add($t) }
if ($LASTEXITCODE -ne 0) { Write-Host "install.ps1: the install in WSL failed (exit $LASTEXITCODE)"; exit $LASTEXITCODE }
$ws = New-Object -ComObject WScript.Shell
$lnk = $ws.CreateShortcut($keep)
$lnk.TargetPath = $conhost
$lnk.Arguments = $keepArgs
$lnk.Description = 'Keeps WSL running while you are signed in, so the workstation dashboard stays up.'
$lnk.Save()
$running = @(Get-CimInstance Win32_Process -Filter "Name='wsl.exe'" | Where-Object { $_.CommandLine -like '*--exec sleep infinity*' })
if ($running.Count -eq 0) { Start-Process -FilePath $conhost -ArgumentList $keepArgs -WindowStyle Hidden }
Write-Host "WSL keeps running while you are signed in (remove the shortcut '$keep' to stop that)."
# `job install` prints the dashboard address as its last line
$url = $printed | ForEach-Object { [regex]::Matches($_, 'https?://[^\s]+') | ForEach-Object { $_.Value } } | Select-Object -Last 1
if (-not $url) { Write-Host 'install.ps1: the install printed no dashboard address; open http://localhost:8765 yourself.'; exit 1 }
$url = $url.TrimEnd('/') + '/#setup'
Write-Host "Opening $url"
Start-Process $url
