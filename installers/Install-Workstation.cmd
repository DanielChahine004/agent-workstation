@echo off
rem Agent workstation for Windows, run by a double-click: checks WSL, installs `job` in it (or updates it), starts its
rem services, keeps WSL running while you are signed in, and opens the dashboard on its Setup page. Safe to run again.
rem release.yml writes the repository that publishes the release into the next line.
set "REPO=DanielChahine004/agent-workstation"
title Agent workstation
echo Agent workstation: installing or updating, then opening the dashboard...
echo.
powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "$env:JOB_CLICK='1'; $u='https://github.com/%REPO%/releases/latest/download/install.ps1'; try { & ([scriptblock]::Create((Invoke-RestMethod $u))) } catch { Write-Host ('The install stopped: ' + $_.Exception.Message) }"
echo.
pause
