#!/bin/sh
# Install the push add-on as a system app: copy this folder into the apps folder and make its state.
#   install.sh --sub https://DASHBOARD [--from PYTHON_WEBPUSH_DIR] [--apps-dir DIR] [--state-dir DIR] [--job PATH_TO_job]
# --sub   the dashboard's https address: the VAPID contact (RFC 8292), a URL, never an e-mail address.
# --from  Python's state/webpush folder: its vapid.json and subs.json are COPIED (read only there), so the phones stay subscribed.
#         Without --from a new key pair is made and every device subscribes again.
# --apps-dir  default $JOB_APPS_DIR, else ~/.local/share/job-rs/apps.   --job  default $JOB_BIN, else `job` on PATH.
# --state-dir  the core's state folder (default $JOBS_STATE, else ~/.local/state/job): the add-on's keys and subscriptions go to <state-dir>/apps-data/push.
# The server finds the app at its next request; nothing is restarted.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
sub= from= apps="${JOB_APPS_DIR:-$HOME/.local/share/job-rs/apps}" job="${JOB_BIN:-job}" state="${JOBS_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/job}"
while [ $# -gt 0 ]; do
  case "$1" in
    --sub) sub=$2; shift 2 ;;
    --from) from=$2; shift 2 ;;
    --apps-dir) apps=$2; shift 2 ;;
    --state-dir) state=$2; shift 2 ;;
    --job) job=$2; shift 2 ;;
    *) echo "install.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done
[ -n "$sub" ] || { echo "install.sh: --sub https://DASHBOARD is required" >&2; exit 2; }
dest="$apps/push"
data="$state/apps-data/push"
[ ! -e "$dest" ] && [ ! -e "$data" ] || { echo "install.sh: $dest or $data exists: already installed (remove both to start again)" >&2; exit 1; }
# the app folder goes in by `job app install` (a checked snapshot copy, which prints the command the app will run)
JOB_APPS_DIR="$apps" JOBS_STATE="$state" "$job" app install "$here"
if [ -n "$from" ]; then "$job" _push init --state "$data" --sub "$sub" --from "$from"; else "$job" _push init --state "$data" --sub "$sub"; fi
echo "push add-on installed in $dest"
