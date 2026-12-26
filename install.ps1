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
# ---- The Windows helper (winhelp/) ----
# While Linux is stopped, the helper shows a page with Start Linux at the dashboard's address. It has its own Startup shortcut, its
# own files and its own Installed apps entry, and never changes the shortcut above: if it is missing, blocked, crashes or is removed,
# WSL keeps running as before (winhelp/tests/install_ps1.rs checks this part).
$helperDir = Join-Path $env:LOCALAPPDATA 'agent-workstation'
$helperExe = Join-Path $helperDir 'workstation-helper.exe'
$helperLnk = Join-Path ([Environment]::GetFolderPath('Startup')) 'Agent workstation (Windows helper).lnk'
$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\AgentWorkstationHelper'
# Stops the installed helper (only the program at this path) and waits until it has exited, so its file can be replaced or removed.
function Stop-Helper {
    $ids = @(Get-CimInstance Win32_Process -Filter "Name='workstation-helper.exe'" | Where-Object { $_.ExecutablePath -eq $helperExe } | ForEach-Object { $_.ProcessId })
    if ($ids.Count -eq 0) { return }
    Stop-Process -Id $ids -Force -ErrorAction SilentlyContinue # one that exited meanwhile is gone already
    Wait-Process -Id $ids -Timeout 20 -ErrorAction SilentlyContinue
    # still running = not exited and still this program: an exited process can stay listed while a handle to it is open, and its id
    # can go to a new process (CI run 51940808250 reported an exited stand-in as "did not exit")
    $left = @(Get-Process -Id $ids -ErrorAction SilentlyContinue | Where-Object { -not $_.HasExited -and $_.Path -eq $helperExe })
    if ($left.Count -gt 0) { throw "the running helper (process $($left.Id -join ', ')) did not exit within 20 s" }
}
# The version a helper program answers to `--version`; throws unless it runs and answers.
function Get-HelperVersion([string]$exe) {
    try { $v = (& $exe --version | Out-String).Trim() } catch { throw "$exe does not run ($($_.Exception.Message))" }
    if ($LASTEXITCODE -ne 0 -or $v -notmatch '^workstation-helper (\S+)$') { throw "$exe does not answer --version (exit $LASTEXITCODE`: $v)" }
    $Matches[1]
}
# '' if the helper can tell here whether Linux runs (every WSL distribution is WSL 2; the program decides, `--wsl-check`), else why
# not (review 4, 8).
function Test-Wsl2([string]$exe) {
    $said = (& $exe --wsl-check 2>&1 | Out-String).Trim()
    if ($LASTEXITCODE -eq 0) { return '' }
    if (-not $said) { $said = "it gave exit $LASTEXITCODE" }
    $said
}
# Downloads the helper beside the installed one and checks its checksum and that it runs; only then is the installed one stopped and
# replaced (review 2, R4). Returns the new version; throws naming why, with nothing installed changed.
function Install-HelperFile {
    New-Item -ItemType Directory -Force $helperDir | Out-Null
    $new = Join-Path $helperDir 'workstation-helper.new.exe'
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$base/workstation-helper.exe" -OutFile $new
        # to a file: a release serves .sha256 as binary, and Windows PowerShell then gives its Content as bytes, not text
        Invoke-WebRequest -UseBasicParsing -Uri "$base/workstation-helper.exe.sha256" -OutFile "$new.sha256"
        $want = ((Get-Content -Raw "$new.sha256").Trim() -split '\s+')[0].ToLower()
        if ($want -notmatch '^[0-9a-f]{64}$') { throw "workstation-helper.exe.sha256 holds no SHA-256 ($want)" }
        # .NET, not the hashing cmdlet: that one comes from a script module, which Windows PowerShell may fail to load (it did on CI)
        $sha = [Security.Cryptography.SHA256]::Create()
        try { $got = ([BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($new))) -replace '-', '').ToLower() } finally { $sha.Dispose() }
        if ($want -ne $got) { throw "workstation-helper.exe has checksum $got, the release says $want" }
        $ver = Get-HelperVersion $new
        $notHere = Test-Wsl2 $new
        if ($notHere) { throw "the helper cannot work on this PC: $notHere" }
        Stop-Helper
        Move-Item -Force $new $helperExe
        $ver
    } finally {
        foreach ($f in $new, "$new.sha256") { if (Test-Path $f) { Remove-Item -Force $f } }
    }
}
# Writes the uninstaller and the helper's entry in Installed apps (this user only, no administrator). The uninstaller removes the
# helper's shortcut, program, data and entry, and nothing else.
function Register-Helper([string]$ver) {
    $un = Join-Path $helperDir 'uninstall-helper.ps1'
    $text = @'
# Removes the Windows helper: its Startup shortcut, its program and data, and its Installed apps entry. Nothing else is changed.
# The shortcut's folder is found when this runs, so this file holds no user folder (-Startup is for tests).
param([string]$Startup = [Environment]::GetFolderPath('Startup'))
$ErrorActionPreference = 'Stop'
$dir = Split-Path -Parent $PSCommandPath
$exe = Join-Path $dir 'workstation-helper.exe'
$ids = @(Get-CimInstance Win32_Process -Filter "Name='workstation-helper.exe'" | Where-Object { $_.ExecutablePath -eq $exe } | ForEach-Object { $_.ProcessId })
if ($ids.Count -gt 0) {
    Stop-Process -Id $ids -Force
    Wait-Process -Id $ids -Timeout 20 -ErrorAction SilentlyContinue
}
foreach ($p in (Join-Path $Startup 'Agent workstation (Windows helper).lnk'), $exe, (Join-Path $dir 'helper')) { if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Recurse -Force } }
$key = 'UNINSTALL_KEY'
if (Test-Path $key) { Remove-Item -Force $key }
Remove-Item -Force $PSCommandPath
if (-not (Get-ChildItem $dir -Force)) { Remove-Item $dir }
Write-Host 'The Windows helper is removed.'
'@
    Set-Content -Encoding ascii -Path $un -Value $text.Replace('UNINSTALL_KEY', $uninstallKey)
    New-Item -Force $uninstallKey | Out-Null
    foreach ($kv in @(
        @('DisplayName', 'Agent workstation (Windows helper)'), @('DisplayVersion', $ver), @('Publisher', 'Agent workstation'),
        @('UninstallString', "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$un`""), @('InstallLocation', $helperDir))) {
        New-ItemProperty -Force -Path $uninstallKey -Name $kv[0] -Value $kv[1] | Out-Null
    }
    foreach ($n in 'NoModify', 'NoRepair') { New-ItemProperty -Force -Path $uninstallKey -Name $n -PropertyType DWord -Value 1 | Out-Null }
}
# Writes the helper's own Startup shortcut, restarts the helper with the shortcut's arguments, and returns '' if that process still
# runs three seconds later, else why not (review 2, R2). The running helper is stopped first, so the check is of the process just
# started, never of an older one (review 3, N5).
function Start-Helper([int]$port) {
    $a = "--port $port"
    $lnk = (New-Object -ComObject WScript.Shell).CreateShortcut($helperLnk)
    $lnk.TargetPath = $helperExe
    $lnk.Arguments = $a
    $lnk.WorkingDirectory = $helperDir
    $lnk.Description = 'Shows a Start Linux page at the workstation dashboard address while Linux is stopped.'
    $lnk.Save()
    Stop-Helper
    $p = Start-Process -FilePath $helperExe -ArgumentList $a -WorkingDirectory $helperDir -PassThru
    Start-Sleep -Seconds 3
    if (-not $p.HasExited) { return '' }
    "it ended at once with exit $($p.ExitCode)"
}
# The whole helper part. Any failure leaves the PC as it is without the helper, and says so; it never stops the install.
function Install-WindowsHelper([int]$port) {
    try {
        try { $ver = Install-HelperFile } catch {
            if (-not (Test-Path $helperExe)) {
                # named fallback: without the helper the PC works as before it
                Write-Host "install.ps1: the Windows helper was not installed ($($_.Exception.Message)); WSL keeps running as before, without the Start Linux page."
                return
            }
            # named fallback: the download failed, so the helper already installed is kept; it is restarted below and its shortcut
            # and uninstaller are written again
            Write-Host "install.ps1: the new Windows helper was not installed ($($_.Exception.Message)); the one already installed is kept and restarted."
            $ver = Get-HelperVersion $helperExe
        }
        # review 4, 8: where the helper cannot tell whether Linux runs (a WSL 1 distribution) it is neither run nor started at sign-in
        $notHere = Test-Wsl2 $helperExe
        if ($notHere) {
            Stop-Helper
            if (Test-Path -LiteralPath $helperLnk) { Remove-Item -Force -LiteralPath $helperLnk }
            Write-Host "install.ps1: the Windows helper is not started ($notHere); WSL keeps running as before, without the Start Linux page."
            return
        }
        Register-Helper $ver
        $why = Start-Helper $port
        if (-not $why) {
            Write-Host "The Windows helper $ver runs: while Linux is stopped, the dashboard address shows a Start Linux page (remove it in Settings > Apps > Installed apps)."
        } else {
            Write-Host "install.ps1: the Windows helper $ver was installed but is not running ($why; its record: $helperDir\helper\record.tsv); WSL keeps running as before, without the Start Linux page."
        }
    } catch {
        Write-Host "install.ps1: the Windows helper part failed ($($_.Exception.Message)); WSL keeps running as before."
    }
}
# ---- end of the Windows helper ----
if ($DryRun) {
    Write-Host "dry-run: WSL is installed (default distribution first of: $($distros -join ', '))"
    Write-Host "dry-run: would run: wsl.exe -- sh -c `"$line`""
    Write-Host "dry-run: would write the shortcut $keep ($conhost $keepArgs), start it, and open the dashboard address the install prints"
    Write-Host "dry-run: would download $base/workstation-helper.exe (checksum checked) to $helperExe, write its own shortcut $helperLnk, start it, and add 'Agent workstation (Windows helper)' to Installed apps"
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
# the helper comes before the address check, so it is installed even when the address cannot be read (review B2)
$port = 8765
if ($url) { $port = ([uri]$url).Port }
Install-WindowsHelper $port
if (-not $url) { Write-Host 'install.ps1: the install printed no dashboard address; open http://localhost:8765 yourself.'; exit 1 }
$url = $url.TrimEnd('/') + '/#setup'
Write-Host "Opening $url"
Start-Process $url
