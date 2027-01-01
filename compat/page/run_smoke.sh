#!/bin/sh
# The page smoke test of design section 6, in the three ways it runs. Usage: run_smoke.sh PATH_TO_JOB_BINARY
# Needs a Python with playwright (PAGE_TEST_PYTHON, default ~/opt/jobs/.pagetest-venv/bin/python) and Chromium's shared libraries
# (PLAYWRIGHT_LIBS, default ~/.cache/ms-playwright-libs/root/usr/lib/x86_64-linux-gnu, put on LD_LIBRARY_PATH).
# Exit 0 when all pass (also: no machine path in web, src, assets; the offline copy): no JavaScript error, no request for a dropped route, the Map drawn.
set -e
# The browser scripts each start their own server on a free port and their own scratch folder, so they run side by side, at most
# SMOKE_JOBS at once (default 8; SMOKE_SERIAL=1: one after another). Their output is printed in this order once all have ended, then
# one line: scripts run, failed, wall time. A script that is killed, or whose shell is, counts as FAILED under its title.
# Why 8: all at once reached the 6.5 GB limit of the job that runs them, and at 12 pages still timed out on a loaded machine.
d=$(cd "$(dirname "$0")" && pwd)
job=${1:?path to the job binary}
py=${PAGE_TEST_PYTHON:-$HOME/opt/jobs/.pagetest-venv/bin/python}
export LD_LIBRARY_PATH=${PLAYWRIGHT_LIBS:-$HOME/.cache/ms-playwright-libs/root/usr/lib/x86_64-linux-gnu}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
web=$(cd "$d/../.." && pwd)/web
echo "== no machine path in the page (item 10)"
! grep -rnE '/home/[h]|Users.{0,4}[h]' "$d/../../web" "$d/../../src" "$d/../../assets"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/run_smoke.XXXX")
n=0
started=$(date +%s)
cap=${SMOKE_JOBS:-8}
case $cap in ''|*[!0-9]*|0) echo "run_smoke: SMOKE_JOBS must be a whole number from 1 up, got '$cap'" >&2; exit 2 ;; esac
[ -z "${SMOKE_SERIAL:-}" ] || cap=1
pids=
# No smoke server may read this machine's disks (a nearly full drive adds a "Disk space low" item and the counts come out one
# high), as in tests/common. Several scripts drop every JOB_ variable before starting their server, so the setting travels with
# the job they are given: a wrapper that pins both lines unless the script sets its own (a disk-warning smoke does that).
export JOB_DISK_WARN=0 JOB_DISK_FLOOR=0
real=$(cd "$(dirname "$job")" && pwd)/$(basename "$job")
job=$tmp/job
printf '#!/bin/sh\nexport JOB_DISK_WARN="${JOB_DISK_WARN-0}" JOB_DISK_FLOOR="${JOB_DISK_FLOOR-0}"\nexec "%s" "$@"\n' "$real" > "$job"
chmod +x "$job"
slot() {   # wait until fewer than $cap scripts are alive (an ended one is reaped while the shell waits for sleep)
  while :; do
    alive= held=0
    for p in $pids; do if kill -0 "$p" 2>/dev/null; then alive="$alive $p"; held=$((held + 1)); fi; done
    pids=$alive
    [ "$held" -ge "$cap" ] || return 0
    sleep 1
  done
}
step() {   # step TITLE COMMAND...: run one script in the background, once there is a free place
  n=$((n + 1)); f="$tmp/$(printf %02d $n)"; printf "%s\n" "$1" > "$f.title"; shift
  slot
  one "$f" "$@" &
  pids="$pids $!"
}
one() {   # one FILE COMMAND...: the command's output to FILE.out, its exit code to FILE.rc (set -e must not end the shell first)
  f=$1; shift
  if "$@" > "$f.out" 2>&1; then echo 0 > "$f.rc"; else echo $? > "$f.rc"; fi
}
step "== the Rust server on the fixture state, phone size" "$py" "$d/page_smoke.py" --job "$job" --viewport mobile
step "== the stand-in server: it refuses to start when a golden it serves is missing or unusable" "$py" -B "$d/test_stub_server.py"
step "== the edited page against the reference answers of every block (stub server), phone size" "$py" "$d/page_smoke.py" --stub-page "$web" --viewport mobile
step "== the same, desktop size" "$py" "$d/page_smoke.py" --stub-page "$web" --viewport desktop
step "== the offline copy: server stopped after one visit, the page opens and lists the apps" "$py" "$d/offline_check.py" "$job"
step "== the Setup page at 390 px: rows drawn, no JavaScript error, the Install button runs a stub installer" "$py" "$d/setup_smoke.py" --job "$job" ${SETUP_SHOT:+--shot "$SETUP_SHOT"}
step "== the Versions page at 390 px: lineage, forks, mode switch, scroll kept across the refresh, no JavaScript error" "$py" "$d/versions_smoke.py" --job "$real" ${VERSIONS_SHOT:+--shot "$VERSIONS_SHOT"}
step "== voice_audio.js with a stubbed audio device: a frame after close() (the worklet's last one) throws nothing and reaches no hook" "$py" "$d/voice_audio_smoke.py"
step "== the voice-act card at 390 px: a waiting act shows under the pills, survives redraws, Approve runs it, no JavaScript error" "$py" "$d/voice_act_smoke.py" --job "$job" ${VOICE_ACT_SHOT:+--shot "$VOICE_ACT_SHOT"} ${VOICE_MAP_SHOT:+--shot-line "$VOICE_MAP_SHOT"}
step "== an --on job at 390 px: the command as given, the generated script in a closed fold that stays open across redraws" "$py" "$d/oncmd_smoke.py" --job "$job" ${ONCMD_SHOTS:+--shots "$ONCMD_SHOTS"}
step "== the scoring tag at 390 px: beside the title of a --score job on its live, held and finished cards, no JavaScript error" "$py" "$d/score_tag_smoke.py" --job "$job" ${SCORE_SHOT:+--shot "$SCORE_SHOT"}
step "== the last-changed times on the Activity tab: an edit of the tree or of a Now line makes its card and heading recent" "$py" "$d/ages_smoke.py" --job "$job"
step "== the voice card on the Map at 390 px: no switches, each one stored off named in one hint line, the sign-in card says what Claude can do, no JavaScript error" "$py" "$d/voice_switch_smoke.py" --job "$job" ${VOICE_SWITCH_SHOT:+--shot "$VOICE_SWITCH_SHOT"}
step "== answer by tap at 390 px: a held question's buttons, picks kept across redraws, the tap reaches the waiting hook, no sideways scroll, no JavaScript error" "$py" "$d/tapanswer_smoke.py" --job "$job" ${TAPANSWER_SHOT:+--shot "$TAPANSWER_SHOT"}
step "== the loop switch on the Activity cards at 390 px and desktop: on, end time, counts, a decision opened and overruled, off, redraws, no JavaScript error" "$py" "$d/loop_smoke.py" --job "$job" ${LOOP_SHOTS:+--shots "$LOOP_SHOTS"}
step "== the Away sheet at 390 px: the stand-in switched on after a confirm, the skipped projects, the report, off, no sideways scroll, no JavaScript error" "$py" "$d/away_smoke.py" --job "$job" ${AWAY_SHOTS:+--shots "$AWAY_SHOTS"}
step "== the Skills panel on the Machine tab at 390 and 1280 px: both groups, preload labels, no sideways scroll, no redraw across polls" "$py" "$d/skills_smoke.py" --job "$job" ${SKILLS_SHOTS:+--shots "$SKILLS_SHOTS"}
step "== correspondence titles stay on one row at 375, 390 and 1280 px: shrunk to fit, cut with … only past 75%" "$py" "$d/title_row_smoke.py" --job "$job"
step "== the command card at 390 px: a deletion drawn with its sizes and files, Cancel runs nothing, the tap deletes only what is listed, no JavaScript error" "$py" "$d/command_smoke.py" --job "$job" ${COMMAND_SHOTS:+--shots "$COMMAND_SHOTS"}
step "== a card that deletes in a frozen folder at 390 px: marked FROZEN, one tap only arms, the second control deletes only what is listed, no JavaScript error" "$py" "$d/frozen_smoke.py" --job "$job" ${FROZEN_SHOTS:+--shots "$FROZEN_SHOTS"}
step "== the message to every session at 390 px: who it reaches, Cancel and an empty box send nothing, a refusal keeps the text, the outcome is shown, no JavaScript error" "$py" "$d/message_all_smoke.py" --job "$job" ${COMMAND_SHOTS:+--shots "$COMMAND_SHOTS"}
step "== what waits on the user at 390 px: the count on the Map, its list, a comment on a plan, Back to the list, no JavaScript error" "$py" "$d/waiting_smoke.py" --job "$job" ${COMMAND_SHOTS:+--shots "$COMMAND_SHOTS"}
step "== the one Waiting on you list at 390 and 1280 px: groups and counts, batch approve of in-repo plans only, Done on an outside item, the pill equals the list, no JavaScript error" "$py" "$d/waitq_smoke.py" --job "$job" ${WAITQ_SHOTS:+--shots "$WAITQ_SHOTS"}
step "== the Waiting on you count at 390 px equals the server's list, on one of each kind, no JavaScript error" "$py" "$d/waitlist_smoke.py" --job "$job"
step "== the decision tree at 390 px: button, tree drawn, zoom changes the detail, a tap opens the node, view kept across redraws, the Working notes link, a project with no tree, a bad file names its line" "$py" "$d/tree_smoke.py" --job "$job" ${TREE_OUT_SHOT:+--shot-out "$TREE_OUT_SHOT"} ${TREE_IN_SHOT:+--shot-in "$TREE_IN_SHOT"}
step "== a local agent's question at 390 and 1280 px: answer buttons, a tap and typed text reach its inbox, a draft survives redraws, a Claude question has none, no JavaScript error" "$py" "$d/qanswer_smoke.py" --job "$job" ${QANSWER_SHOTS:+--shots "$QANSWER_SHOTS"}
step "== a local session's chat at 390 px on two real agents and a stub model: names not ids, queued then delivered, a question, folds, menu and typed text kept, End session, no sideways scroll" "$py" "$d/chat_smoke.py" --job "$job" ${CHAT_SHOTS:+--shots "$CHAT_SHOTS"}
step "== a local session beside a Claude one at 390 px: the same marks, state words, card and list; the chip opens the chat, an ended one leaves the Map after 15 min, a killed one reads Stopped" "$py" "$d/localparity_smoke.py" --job "$job" ${LOCALPARITY_SHOTS:+--shots "$LOCALPARITY_SHOTS"}
step "== a session's side panel at 1440 and 720 px and its sheet at 390 and 320 px: the Open in Claude button inside, the page scrolls beside the panel and not behind the sheet, positions kept across redraws" "$py" "$d/deskpanel_smoke.py" --job "$job" ${DESKPANEL_SHOTS:+--shots "$DESKPANEL_SHOTS"}
step "== the VPN time on the Map and in Machine -> Setup at 375 and 390 px: up, limit, history, down, unknown, absent, kept across polls, no sideways scroll" "$py" "$d/vpn_smoke.py" --job "$job" ${VPN_SHOTS:+--shots "$VPN_SHOTS"}
step "== the Asked sheet at 390 px and wide: the pill's count, Unread first, a tap opens and marks read, More and the open row kept across redraws, empty, building and unreadable states, no sideways scroll" "$py" "$d/asked_smoke.py" --job "$job" ${ASKED_SHOTS:+--shots "$ASKED_SHOTS"}
step "== the VPN Reconnect button at 390 px: on the Map's VPN line and the Waiting item, one POST a tap, each state of a run, polls and redraws, the news link and the push address, none when not set up" "$py" "$d/vpnbtn_smoke.py" --job "$job" ${VPNBTN_SHOTS:+--shots "$VPNBTN_SHOTS"}
step "== the live view of the VPN sign-in page at 390 px: opens only on a tap, a frame, a scaled tap, the text once, close and end reasons, and nothing of it on disk (browser profile and server)" "$py" "$d/vpnview_smoke.py" --job "$job" ${VPNVIEW_SHOTS:+--shots "$VPNVIEW_SHOTS"}
step "== a tap on a project on the Map: its sessions listed, also at 390 px, a project with none says so, no JavaScript error" "$py" "$d/project_sheet_smoke.py" --job "$job" ${PROJECT_SHOT:+--shot "$PROJECT_SHOT"}
step "== the pills above the Map at 320 to 430 px: one row with every pill at once, Sessions off and on, no sideways scroll, a tap moves no other pill" "$py" "$d/pillrow_smoke.py" --job "$job" ${PILLROW_SHOTS:+--shots "$PILLROW_SHOTS"}
step "== the live state at 375, 390 and 1280 px: stale, paused and down show the dot alone on a phone, a tap shows the words" "$py" "$d/live_dot_smoke.py" --job "$job" ${LIVE_DOT_SHOTS:+--shots "$LIVE_DOT_SHOTS"}
step "== Later on the Waiting on you list at 320 to 430 px: put aside until a date or an event and back, the sheet and the opened line kept across redraws, the four pictured states" "$py" "$d/aside_smoke.py" --job "$job" ${ASIDE_SHOTS:+--shots "$ASIDE_SHOTS"}
step "== a project's overview page at 390 px: the button under Decision tree, opened in a frame that runs no script and loads nothing from the web, Back returns, none without the file" "$py" "$d/overview_smoke.py" --job "$job" ${OVERVIEW_SHOTS:+--shots "$OVERVIEW_SHOTS"}
step "== our own colours on the Map's cluster machines at 1440x900, light and dark: a job of an idle session, one with no session or project, and our load with no job are not the grey of other users; a job has its session card's colour" "$py" "$d/colour_smoke.py" --job "$job" ${COLOUR_SHOTS:+--shots "$COLOUR_SHOTS"}
step "== a link-lost cluster job at 390 px: one card through link lost and running, on its machine on the Map, its waiting job says so, the VPN warning counts it, no JavaScript error" "$py" "$d/linklost_smoke.py" --job "$job"
step "== what a person met in round 1, at 390 px on the test copy: answered here not on the PC, a tap shows at once, the sessions heading counts its cards, a hold's end, a waiting job's chain, Queued not Started, held jobs in words" "$py" "$d/person_smoke.py" --job "$job" ${PERSON_SHOTS:+--shots "$PERSON_SHOTS"}
step "== a local or Claude session row with long names at 320, 375 and 390 px keeps its mark and wraps at words; a killed or ended local session moves no tile on the Map" "$py" "$d/rows_smoke.py" --job "$job" ${ROWS_SHOTS:+--shots "$ROWS_SHOTS"}
step "== answering where the question is listed, at 390 px: a two-question ask with a typed Other in the sheet and on the agent's card, answered after a reload, a lapsed hold listed with one line and no options" "$py" "$d/cardq_smoke.py" --job "$job" ${CARDQ_SHOTS:+--shots "$CARDQ_SHOTS"}
step "== getting a blocked job going at 390 px on the test copy: the chain as rows, every row and after chip opens its job, the blocked job's two buttons, each act said in words also when it fails at once" "$py" "$d/chain_smoke.py" --job "$job" ${CHAIN_SHOTS:+--shots "$CHAIN_SHOTS"}
step "== smooth on a phone, at 390 px on a made-up state of the measured size: a sheet fetches no font on a tap, a tap and a swipe onto the Map do not restyle the whole page over and over" "$py" "$d/phone_smoke.py" --job "$job"
step "== the status poll at 390 px: a 304 redraws nothing and keeps scroll, sheet and typed text, one poll in flight when it hangs" "$py" "$d/poll_smoke.py" --job "$job"
step "== the first status request after a pause, on made-up projects with long research trees: not over 100 ms more than the requests that follow" "$py" "$d/first_status_smoke.py" --job "$job"
step "== the agent list sent as changes, at 390 px: after a change, a departure, a new one and a new order the page holds the whole answer's list; a change that does not fit asks for the whole list" "$py" "$d/delta_smoke.py" --web "$web"
step "== the agent list sent as field changes, at 390 px: changed fields, appended, slid and edited lists, a lost field, new, gone and reordered sessions give the whole answer's list; a change that does not fit asks for the whole list" "$py" "$d/agent_fields_smoke.py" --web "$web"
step "== the slim first answer at 390 px: the Map drawn without the heavy fields, the next poll at once brings them, sheets opened in between fill in, the lists then equal the whole answer's; an older server still works" "$py" "$d/slim_smoke.py" --web "$web"
step "== the agent list sent as changes, page and server together: made-up sessions that work, come, close, leave and change places, the page's list equals the whole answer after every step" "$py" "$d/delta_live_smoke.py" --job "$job"
step "== the job list sent as changes, at 390 px with a job's sheet open: after changed fields, a lost field, an ended, new and gone job and a new order the page holds the whole answer's jobs; a change that does not fit asks for the whole list" "$py" "$d/jobs_delta_smoke.py" --web "$web"
step "== the job list sent as changes, page and server together: short real jobs that start, progress, are held, end, lose a field and are removed, the page's jobs equal the whole answer after every step" "$py" "$d/jobs_delta_live_smoke.py" --job "$job"
step "== the use counts at 390 px: each tab switch and sheet posts one name on the server's list and nothing else, a failing post changes nothing seen" "$py" "$d/use_smoke.py" --web "$web"
step "== a repeat visit's first status request travels while the page is read: the worker asks at navigation, once a visit, and a lost one is asked again" "$py" "$d/early_status_smoke.py" --web "$web"
step "== the field probe at 390 px: summaries of numbers and fixed labels each minute and on hiding, a missing route changes nothing" "$py" "$d/probe_smoke.py" --web "$web"
step "== the side routes (Go card, desk commands, voice acts, machines) at 390 px: fetched when the status names a new version, polled as before without one" "$py" "$d/side_smoke.py" --web "$web"
step "== a failed poll at 390 px: one shows no error line and moves nothing, three in a row show it" "$py" "$d/pollerr_smoke.py" --job "$job"
step "== the hour of edits on a card goes by the status time: an edit over an hour old is left out even when the record holds it" "$py" "$d/edits_age_smoke.py" --web "$web"
step "== an idle session whose events age past the 30 minute window keeps its list version: no change names it until a new event" "$py" "$d/idle_still_smoke.py" --job "$job"
wait
bad=0 failed=0 names=
for f in "$tmp"/*.title; do
  b=${f%.title}; cat "$f"
  if [ -e "$b.out" ]; then cat "$b.out"; fi
  if [ -e "$b.rc" ]; then r=$(cat "$b.rc"); else r=; fi
  [ "$r" = 0 ] && continue
  if [ -n "$r" ]; then echo "FAILED (exit $r)"; else echo "FAILED (killed: no exit code)"; fi
  bad=1; failed=$((failed + 1)); t=$(cat "$f"); t=${t#== }; names="$names${names:+; }${t%%:*}"
done
if [ "$failed" = 0 ]; then said="0 failed"; else said="$failed FAILED ($names)"; fi
echo "run_smoke: $n scripts run, $said, wall $(($(date +%s) - started)) s"
exit $bad
