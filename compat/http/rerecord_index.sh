#!/bin/sh
# Re-records the goldens of the page files (index 001 003 004, sw.js 007, map.js 009) after a change in web/, in one step: builds the pinned source from THIS checkout's
# web/, captures from it, copies the answers and updates _source.json. Run it for every change of web/index.html, web/map.js or web/sw.js.
#   COMPAT_PY_ROOT=<Python workstation repo> rerecord_index.sh DEST "what changed"
# DEST (new folder) gets src/ (pass it on as --src) and cap/.
set -eu
dest=${1:?DEST}
why=${2:?what changed}
here=$(cd "$(dirname "$0")" && pwd)
base=$(sed -n 's/^# *base commit: *//p' "$here/BASE_COMMIT")
[ ! -e "$dest" ] || { echo "rerecord_index: $dest exists; give a new folder" >&2; exit 1; }
mkdir -p "$dest"
head=$(sh "$here/make_pinned_src.sh" "$base" "$dest/src" | tail -1)
python3 "$here/capture_http.py" --src "$dest/src" --out "$dest/cap"
for f in 001_root 003_index_html 004_index_gzip 007_sw_js 009_map_js; do cp "$dest/cap/$f.json" "$here/golden/$f.json"; done
python3 - "$here/golden/_source.json" "$head" "$why" <<'PY'
import json, sys, time
p, head, why = sys.argv[1:]
d = json.load(open(p))
d["python_workstation_commit"] = head
d["index_and_status_note"] = d["index_and_status_note"].rstrip() + f" Index re-recorded {time.strftime('%d %b %Y')} for {why}."
open(p, "w").write(json.dumps(d, indent=1) + "\n")
PY
echo "re-recorded from $head; compare with --src $dest/src"
