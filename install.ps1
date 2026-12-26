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
# WSL stops a distribution once no Windows program is attached to it, which would stop the dashboard with it. One shortcut in the
# Startup folder keeps it running from each sign-in. It runs the Windows helper (winhelp/): the helper keeps a hidden `wsl.exe` attached
# and, while Linux is stopped, shows a page with Start Linux at the dashboard's address. Only if the helper could not be started at all
# (missing, not a program, or blocked) does the same shortcut run the old keeper, a hidden `sleep infinity` (Get-HelperArgs).
$keep = Join-Path ([Environment]::GetFolderPath('Startup')) 'Agent workstation (keeps WSL running).lnk'
$conhost = Join-Path $env:SystemRoot 'System32\conhost.exe'
$keepArgs = '--headless wsl.exe --exec sleep infinity'
$helperDir = Join-Path $env:LOCALAPPDATA 'agent-workstation'
$helperExe = Join-Path $helperDir 'workstation-helper.exe'
$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\AgentWorkstationHelper'
$defaultPort = 8765
# The Startup line. cmd expands %LOCALAPPDATA% itself, so the shortcut holds no user name, and `cd` takes the rest of its line, so a
# space in the profile folder needs no quotes. The old keeper runs only on the codes cmd gives a program that could not start: 9009 not
# found (or the folder is missing), 5 access denied, 193 and 216 not a Windows program, 225 blocked as malware, 1260 blocked by policy,
# 4551 blocked by Smart App Control or application control. The helper's own exits (0, 2, 3; main.rs) and a killed helper start nothing:
# starting Linux is a tap's job, never a side effect (tests: winhelp/tests/install_ps1.rs).
function Get-HelperArgs([int]$port) {
    '--headless cmd.exe /d /v:on /c "set e=9009& cd /d %LOCALAPPDATA%\agent-workstation && (.\workstation-helper.exe --port ' + $port +
    ' & set e=!errorlevel!) & (set f=) & (for %c in (5 193 216 225 1260 4551 9009) do @if !e!==%c set f=1) & if defined f wsl.exe --exec sleep infinity"'
}
# Stops the installed helper and waits until it has exited, so its file can be replaced or removed. Only the program at this path:
# a helper started from anywhere else is not this install's. Its hidden `wsl.exe` keeps running (Linux stays up); a new helper takes
# it over from keeper.pid, and the cmd.exe that ran it ends without starting the old keeper (a killed helper is not "could not start").
function Stop-Helper {
    $ids = @(Get-CimInstance Win32_Process -Filter "Name='workstation-helper.exe'" | Where-Object { $_.ExecutablePath -eq $helperExe } | ForEach-Object { $_.ProcessId })
    if ($ids.Count -eq 0) { return }
    Stop-Process -Id $ids -Force -ErrorAction SilentlyContinue # one that exited meanwhile is gone already
    Wait-Process -Id $ids -Timeout 20 -ErrorAction SilentlyContinue
    $left = @(Get-Process -Id $ids -ErrorAction SilentlyContinue)
    if ($left.Count -gt 0) { throw "the running helper (process $($left.Id -join ', ')) did not exit within 20 s" }
}
# The helper, checksum checked, and its entry in Installed apps; throws naming why it could not. Nothing on disk changes before the
# download and its checksum are good.
function Install-Helper {
    New-Item -ItemType Directory -Force $helperDir | Out-Null
    $new = "$helperExe.new"
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$base/workstation-helper.exe" -OutFile $new
        # to a file: a release serves .sha256 as binary, and Windows PowerShell then gives its Content as bytes, not text
        Invoke-WebRequest -UseBasicParsing -Uri "$base/workstation-helper.exe.sha256" -OutFile "$new.sha256"
        $want = ((Get-Content -Raw "$new.sha256").Trim() -split '\s+')[0].ToLower()
        if ($want -notmatch '^[0-9a-f]{64}$') { throw "workstation-helper.exe.sha256 holds no SHA-256 ($want)" }
        $got = (Get-FileHash -Algorithm SHA256 $new).Hash.ToLower()
        if ($want -ne $got) { throw "workstation-helper.exe has checksum $got, the release says $want" }
        Stop-Helper
        Move-Item -Force $new $helperExe
    } finally {
        foreach ($f in $new, "$new.sha256") { if (Test-Path $f) { Remove-Item -Force $f } }
    }
    # the uninstaller: Settings > Apps > Installed apps > "Agent workstation (Windows helper)" > Uninstall (this user only, no administrator)
    $un = Join-Path $helperDir 'uninstall-helper.ps1'
    Set-Content -Encoding utf8 -Path $un -Value @'
# Removes the Windows helper and points the Startup shortcut back at the old keeper (the dashboard then works as before the helper).
$ErrorActionPreference = 'Stop'
$dir = Split-Path -Parent $PSCommandPath
$exe = Join-Path $dir 'workstation-helper.exe'
$ids = @(Get-CimInstance Win32_Process -Filter "Name='workstation-helper.exe'" | Where-Object { $_.ExecutablePath -eq $exe } | ForEach-Object { $_.ProcessId })
if ($ids.Count -gt 0) {
    Stop-Process -Id $ids -Force
    Wait-Process -Id $ids -Timeout 20 -ErrorAction SilentlyContinue
}
$keep = Join-Path ([Environment]::GetFolderPath('Startup')) 'Agent workstation (keeps WSL running).lnk'
if (Test-Path $keep) {
    $lnk = (New-Object -ComObject WScript.Shell).CreateShortcut($keep)
    $lnk.TargetPath = Join-Path $env:SystemRoot 'System32\conhost.exe'
    $lnk.Arguments = '--headless wsl.exe --exec sleep infinity'
    $lnk.Description = 'Keeps WSL running while you are signed in, so the workstation dashboard stays up.'
    $lnk.Save()
}
foreach ($f in 'workstation-helper.exe', 'helper') { $p = Join-Path $dir $f; if (Test-Path $p) { Remove-Item -Recurse -Force $p } }
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\AgentWorkstationHelper'
if (Test-Path $key) { Remove-Item -Force $key }
Remove-Item -Force $PSCommandPath
if (-not (Get-ChildItem $dir -Force)) { Remove-Item $dir }
Write-Host 'The Windows helper is removed. WSL keeps running from the next sign-in through the old Startup entry.'
'@
    New-Item -Force $uninstallKey | Out-Null
    $ver = ((& $helperExe --version | Out-String).Trim()) -replace '^workstation-helper ', ''
    foreach ($kv in @(
        @('DisplayName', 'Agent workstation (Windows helper)'), @('DisplayVersion', $ver), @('Publisher', 'Agent workstation'),
        @('UninstallString', "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$un`""), @('InstallLocation', $helperDir))) {
        New-ItemProperty -Force -Path $uninstallKey -Name $kv[0] -Value $kv[1] | Out-Null
    }
    foreach ($n in 'NoModify', 'NoRepair') { New-ItemProperty -Force -Path $uninstallKey -Name $n -PropertyType DWord -Value 1 | Out-Null }
}
# Whether the installed helper answers `--version`: a re-run whose download fails keeps it.
function Test-Helper {
    if (-not (Test-Path $helperExe)) { return $false }
    try { $v = (& $helperExe --version | Out-String); return ($LASTEXITCODE -eq 0 -and $v -match '^workstation-helper ') } catch { return $false }
}
# The Startup line to write: the helper's when it is installed now or a working one was already there, else the old keeper.
function Get-StartupArgs([int]$port) {
    try {
        Install-Helper
        return (Get-HelperArgs $port)
    } catch {
        if (Test-Helper) {
            # named fallback: the download failed, so the helper already installed stays, unchanged
            Write-Host "install.ps1: the new Windows helper was not installed ($($_.Exception.Message)); the one already installed stays."
            return (Get-HelperArgs $port)
        }
        # named fallback: without the helper the Startup entry runs the old keeper, and the dashboard works as before
        Write-Host "install.ps1: the Windows helper was not installed ($($_.Exception.Message)); WSL keeps running through the old Startup entry."
        return $keepArgs
    }
}
# Writes the Startup shortcut and starts what it runs (a second helper exits 0 at once, so a re-run starts nothing twice).
function Set-Startup([string]$lnkArgs) {
    $lnk = (New-Object -ComObject WScript.Shell).CreateShortcut($keep)
    $lnk.TargetPath = $conhost
    $lnk.Arguments = $lnkArgs
    $lnk.Description = 'Keeps WSL running while you are signed in, and shows a Start Linux page at the dashboard address while it is stopped.'
    $lnk.Save()
    if ($lnkArgs -ne $keepArgs) {
        Start-Process -FilePath $conhost -ArgumentList $lnkArgs -WindowStyle Hidden
        Write-Host "WSL keeps running while you are signed in, and the dashboard address shows a Start Linux page while Linux is stopped (the Windows helper; remove it in Settings > Apps > Installed apps)."
    } else {
        $running = @(Get-CimInstance Win32_Process -Filter "Name='wsl.exe'" | Where-Object { $_.CommandLine -like '*--exec sleep infinity*' })
        if ($running.Count -eq 0) { Start-Process -FilePath $conhost -ArgumentList $keepArgs -WindowStyle Hidden }
        Write-Host "WSL keeps running while you are signed in (remove the shortcut '$keep' to stop that)."
    }
}
if ($DryRun) {
    Write-Host "dry-run: WSL is installed (default distribution first of: $($distros -join ', '))"
    Write-Host "dry-run: would run: wsl.exe -- sh -c `"$line`""
    Write-Host "dry-run: would download $base/workstation-helper.exe (checksum checked) to $helperExe"
    Write-Host "dry-run: would write the shortcut $keep ($conhost $(Get-HelperArgs $defaultPort)), start it, add 'Agent workstation (Windows helper)' to Installed apps, and open the dashboard address the install prints"
    exit 0
}
$printed = New-Object System.Collections.Generic.List[string]
& wsl.exe -- sh -c $line 2>&1 | ForEach-Object { $t = "$_"; Write-Host $t; $printed.Add($t) }
if ($LASTEXITCODE -ne 0) { Write-Host "install.ps1: the install in WSL failed (exit $LASTEXITCODE)"; exit $LASTEXITCODE }
# `job install` prints the dashboard address as its last line
$url = $printed | ForEach-Object { [regex]::Matches($_, 'https?://[^\s]+') | ForEach-Object { $_.Value } } | Select-Object -Last 1
# the Startup entry comes first, so WSL keeps running even when the address cannot be read (review B2)
$port = $defaultPort
if ($url) { $port = ([uri]$url).Port }
Set-Startup (Get-StartupArgs $port)
if (-not $url) { Write-Host "install.ps1: the install printed no dashboard address; open http://localhost:$defaultPort yourself."; exit 1 }
$url = $url.TrimEnd('/') + '/#setup'
Write-Host "Opening $url"
Start-Process $url
