#!/bin/sh
# Agent workstation for Mac and Linux, run by a double-click (the Mac's "Install Workstation.command", Linux's "Agent workstation" app):
# installs `job` or updates it to the latest release, starts its services and opens the dashboard on its Setup page.
# Running it again is safe: the install writes only what is missing and keeps your settings.
# release.yml writes the repository that publishes the release into the next line
repo="DanielChahine004/agent-workstation"
echo "Agent workstation: installing or updating, then opening the dashboard..."
echo
if curl -fsSL "https://github.com/$repo/releases/latest/download/install.sh" | sh; then
  echo
  echo "Done. If the dashboard did not open by itself, open the address above in your browser."
else
  echo
  echo "The install stopped; the lines above say why. Nothing else was changed."
fi
# keep the window open so its last lines can be read
printf "Press Enter to close this window. "
read -r _ || true
