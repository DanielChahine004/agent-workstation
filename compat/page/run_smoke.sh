#!/bin/sh
# The page smoke test of design section 6, in the three ways it runs. Usage: run_smoke.sh PATH_TO_JOB_BINARY
# Needs a Python with playwright (PAGE_TEST_PYTHON, default ~/opt/jobs/.pagetest-venv/bin/python) and Chromium's shared libraries
# (PLAYWRIGHT_LIBS, default ~/.cache/ms-playwright-libs/root/usr/lib/x86_64-linux-gnu, put on LD_LIBRARY_PATH).
# Exit 0 when all pass (also: no machine path in web, src, assets; the offline copy): no JavaScript error, no request for a dropped route, the Map drawn.
set -e
d=$(cd "$(dirname "$0")" && pwd)
job=${1:?path to the job binary}
py=${PAGE_TEST_PYTHON:-$HOME/opt/jobs/.pagetest-venv/bin/python}
export LD_LIBRARY_PATH=${PLAYWRIGHT_LIBS:-$HOME/.cache/ms-playwright-libs/root/usr/lib/x86_64-linux-gnu}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
web=$(cd "$d/../.." && pwd)/web
echo "== no machine path in the page (item 10)"
! grep -rnE '/home/[h]|Users.{0,4}[h]' "$d/../../web" "$d/../../src" "$d/../../assets"
echo "== the Rust server on the fixture state, phone size"
"$py" "$d/page_smoke.py" --job "$job" --viewport mobile
echo "== the edited page against the reference answers of every block (stub server), phone size"
"$py" "$d/page_smoke.py" --stub-page "$web" --viewport mobile
echo "== the same, desktop size"
"$py" "$d/page_smoke.py" --stub-page "$web" --viewport desktop
echo "== the offline copy: server stopped after one visit, the page opens and lists the apps"
"$py" "$d/offline_check.py" "$job"
echo "== the Setup page at 390 px: rows drawn, no JavaScript error, the Install button runs a stub installer"
"$py" "$d/setup_smoke.py" --job "$job" ${SETUP_SHOT:+--shot "$SETUP_SHOT"}
echo "== the Versions page at 390 px: lineage, forks, mode switch, scroll kept across the refresh, no JavaScript error"
"$py" "$d/versions_smoke.py" --job "$job" ${VERSIONS_SHOT:+--shot "$VERSIONS_SHOT"}
echo "== the voice-act card at 390 px: a waiting act shows under the pills, survives redraws, Approve runs it, no JavaScript error"
"$py" "$d/voice_act_smoke.py" --job "$job" ${VOICE_ACT_SHOT:+--shot "$VOICE_ACT_SHOT"} ${VOICE_MAP_SHOT:+--shot-line "$VOICE_MAP_SHOT"}
echo "== the decision tree at 390 px: button, tree drawn, zoom changes the detail, a tap opens the node, view kept across redraws, a bad file names its line"
"$py" "$d/tree_smoke.py" --job "$job" ${TREE_OUT_SHOT:+--shot-out "$TREE_OUT_SHOT"} ${TREE_IN_SHOT:+--shot-in "$TREE_IN_SHOT"}
