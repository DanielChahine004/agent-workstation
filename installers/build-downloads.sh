#!/bin/sh
# Build the double-click downloads of a release into OUT (release.yml runs it):
#   Install-Workstation.cmd        Windows: double-click (runs install.ps1 with JOB_CLICK=1)
#   Install-Workstation-Mac.zip    Mac: "Install Workstation.command" (zipped, so it keeps its run permission)
#   agent-workstation.deb          Linux (Debian, Ubuntu): opens in the software installer; then "Agent workstation" in the apps
# Usage: build-downloads.sh OWNER/REPO TAG OUT
set -eu
umask 022
repo=${1:?OWNER/REPO}; tag=${2:?TAG}; out=${3:?OUT}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
case "$repo" in */*) ;; *) echo "build-downloads.sh: $repo is not OWNER/REPO" >&2; exit 1 ;; esac
version=${tag#v}
case "$version" in [0-9]*) ;; *) echo "build-downloads.sh: tag $tag does not start with a version number" >&2; exit 1 ;; esac

# the repository that publishes the release goes into each script, as for install.sh
sed "s|^set \"REPO=.*\"|set \"REPO=$repo\"|" "$here/Install-Workstation.cmd" > "$out/Install-Workstation.cmd"
grep -q "REPO=$repo\"" "$out/Install-Workstation.cmd"
sed "s|^repo=.*|repo=\"$repo\"|" "$here/open-workstation.sh" > "$work/open-workstation.sh"
grep -q "^repo=\"$repo\"" "$work/open-workstation.sh"

mkdir -p "$work/mac"
cp "$work/open-workstation.sh" "$work/mac/Install Workstation.command"
chmod 755 "$work/mac/Install Workstation.command"
# a zip entry keeps the run permission in its Unix attributes (python3, so no zip tool is needed)
python3 - "$work/mac/Install Workstation.command" "$out/Install-Workstation-Mac.zip" <<'PY'
import sys, zipfile
src, dst = sys.argv[1], sys.argv[2]
info = zipfile.ZipInfo("Install Workstation.command", date_time=(2026, 1, 1, 0, 0, 0))
info.external_attr = (0o100755 << 16)
info.create_system = 3
info.compress_type = zipfile.ZIP_DEFLATED
with zipfile.ZipFile(dst, "w") as z:
    z.writestr(info, open(src, "rb").read())
PY

p="$work/deb"
mkdir -p "$p/DEBIAN" "$p/usr/bin" "$p/usr/share/applications" "$p/usr/share/icons/hicolor/scalable/apps"
install -m 755 "$work/open-workstation.sh" "$p/usr/bin/agent-workstation"
install -m 644 "$here/agent-workstation.svg" "$p/usr/share/icons/hicolor/scalable/apps/agent-workstation.svg"
cat > "$p/usr/share/applications/agent-workstation.desktop" <<DESK
[Desktop Entry]
Type=Application
Name=Agent workstation
Comment=Install or update the workstation and open its dashboard
Exec=agent-workstation
Icon=agent-workstation
Terminal=true
Categories=Development;Utility;
DESK
cat > "$p/DEBIAN/control" <<CTL
Package: agent-workstation
Version: $version
Section: utils
Priority: optional
Architecture: all
Depends: curl
Maintainer: Agent workstation <179182479+DanielChahine004@users.noreply.github.com>
Homepage: https://github.com/$repo
Description: Run AI agents and long jobs on your computers, and watch them from your phone
 Adds "Agent workstation" to your apps. Opening it installs the job manager for your
 user (or updates it), starts its services and opens the dashboard on its Setup page.
CTL
dpkg-deb --root-owner-group --build "$p" "$out/agent-workstation.deb" >/dev/null
ls -l "$out"
