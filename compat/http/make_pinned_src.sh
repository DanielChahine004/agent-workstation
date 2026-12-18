#!/bin/sh
# The Python checkout the HTTP goldens are recorded from and compared against: Python main at COMMIT, plus this repo's edited page.
#   COMPAT_PY_ROOT=<Python workstation repo> make_pinned_src.sh COMMIT DEST
# DEST (new folder) is a clone of the repo at COMMIT with web/index.html, web/map.js and web/sw.js replaced by this repo's web/ (the page without the six dropped
# features, plan/page_edit/removed.md), committed as one extra commit with a fixed author and date, so its hash is the same on every run of the same inputs.
# Pass DEST to capture_http.py and rust_compare.py as --src. The repo at COMPAT_PY_ROOT is only read.
set -eu
commit=${1:?COMMIT}
dest=${2:?DEST}
: "${COMPAT_PY_ROOT:?COMPAT_PY_ROOT is not set}"
here=$(cd "$(dirname "$0")" && pwd)
web=$(cd "$here/../.." && pwd)/web
[ ! -e "$dest" ] || { echo "make_pinned_src: $dest exists" >&2; exit 1; }
git clone -q --no-hardlinks "$COMPAT_PY_ROOT" "$dest"
git -C "$dest" checkout -q "$commit"
cp "$web/index.html" "$dest/web/index.html"
cp "$web/map.js" "$dest/web/map.js"
cp "$web/sw.js" "$dest/web/sw.js"
git -C "$dest" add web/index.html web/map.js web/sw.js
GIT_AUTHOR_NAME=compat GIT_AUTHOR_EMAIL=compat@example.invalid GIT_COMMITTER_NAME=compat GIT_COMMITTER_EMAIL=compat@example.invalid \
GIT_AUTHOR_DATE="2026-12-17T00:00:00+00:00" GIT_COMMITTER_DATE="2026-12-17T00:00:00+00:00" \
  git -C "$dest" commit -q -m "edited page on top of $commit" --allow-empty
git -C "$dest" rev-parse HEAD
