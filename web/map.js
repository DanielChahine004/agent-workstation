/* Map tab: one live flow chart of everything on the machine.
   Projects -> Agents -> Helpers -> Jobs -> Machine. Every visual attribute carries exactly one meaning:
     hue          = which project (stable slot per project, kept in localStorage); grey = not managed by us
     amber / red  = needs you / failed (reserved; used for nothing else)
     shape        = kind of thing: rounded = Claude (agent, smaller = subagent), square = process (job / background task),
                    plain tag = project, gauge = machine resource
     border+motion= state: solid + breathing halo + flowing line = running; dashed = waiting / paused; thin = idle; faded = finished
     shade        = which agent inside a project (lightness steps of the hue; helpers and jobs take their agent's shade)
     line width   = quantity only: every "started by" line is 2 px (fainter when idle); resource bands vary with share (estimates: lighter, capped)
     progress     = thin bar along the bottom edge of a running job
   The machine boxes are gauges: every band ends in its own coloured segment, so the load's composition reads at a glance.
   Horizontal on wide screens, top-to-bottom on phones. Fed by the `status` window event (detail = /api/status snapshot).
   Built as SVG in JS with keyed nodes, so each poll updates in place (CSS transitions, no flicker). */
(() => {
  "use strict";
  const sec = document.getElementById("sec-map");
  if (!sec) return;
  const NS = "http://www.w3.org/2000/svg";
  const STALE_S = 86400, FRESH_S = 900, FAIL_KEEP_S = 120;   // a failed job stays on the map 2 min, as a notice (Activity keeps the history)
  const LIVE = new Set(window.JOB_LIVE);
  // "broke" (a fault) or "check" (a check ran to its end and said no: a result, neutral, no alert) for a failed or lost job, null otherwise.
  // The server decides (job.py fail_kind); a failed job without it is logged and counted as broke, never silently as a result.
  const BAD_ENDS = new Set(["failed", "check-no", "badsetup", "lost"]);
  const failKind = (j) => {
    if (!BAD_ENDS.has(j.state)) return null;
    if (!["broke", "check", "setup"].includes(j.fail_kind)) { console.error("job " + j.id + " is " + j.state + " but the status gives no fail_kind; shown as broke"); return "broke"; }
    return j.fail_kind;
  };
  const LAYER_NAMES = ["Projects", "Agents", "Subagents & tasks", "Jobs", "Machine"];   // column 2: subagents and background commands an agent started
  const FIG_STEP = 30, FIG_HEAD = 34, FIG_MAX = 4;   // stick figures on a job: spacing, headroom above the box they need, most shown (then "+N")
  const ui = { open: new Set() };   // waiting stacks the user opened (by stack key)
  const GB = 2 ** 30;
  const LINE_W = 2;            // every "started by" line (emphasis width; hairline = 1)
  const HR = 20, HB0 = 6;   // session box: height of one subagent/task row, gap above the first
  const JOB_MIN_W = 80;   // phone: "Everything else" takes a box in the running row only while every box stays this wide
  const BAR = 12, BAR0 = 8, ICON = 20, ICON_W = 30, OPEN_W = 29, FIGCOL = 40, FIGCX = 49, PH_SC = 0.7, PH_FIGCOL = 30, PH_FIGCX = 43;   // FIGCOL: column left of the face icon where an agent's stick figure stands, its centre FIGCX px from the card's right edge;   // OPEN_W: room for the "Open in Claude" button on agents   // gauge icon: phone / wide    // gauge bar thickness and its offset from the box edge
  // spacing scale (px): 4 / 8 / 12 / 16 / 24; text sizes: 13 (names) and 11 (everything else); strokes: 1 hairline, 2 emphasis
  const FS1 = 13, FS2 = 11;

  // ---------- styles (own CSS only; colours come from the page's variables, so both themes work)
  const css = document.createElement("style");
  css.id = "map-css";
  css.textContent = `
  #sec-map .mapbox { position: relative; padding: 4px 2px 0; overflow: hidden; }   /* no card: the map sits on the page itself */
  #sec-map svg.mapsvg { display: block; width: 100%; font-family: var(--f-body); overflow: visible; }
  #sec-map .mapbox.quiet { padding-top: 48px; }
  #sec-map svg.mapends { display: block; width: 100%; margin-top: 8px; font-family: var(--f-body); font-size: 11px; overflow: visible; }   /* the next-hour strip under the gauges: same width as they are */
  #sec-map .mapends .ebase { stroke: var(--line); stroke-width: 1; }
  #sec-map .mapends .etk { fill: var(--faint); }
  #sec-map .mapends .etk.now { font-weight: 700; }
  #sec-map .mapends .em { cursor: pointer; outline: none; }
  #sec-map .mapends .em .hit { fill: transparent; }   /* 44 px tall; as wide as 44 px or the midpoint to the next dot */
  #sec-map .mapends .em:focus-visible circle { stroke: var(--accent); stroke-width: 2; }
  #sec-map .mapends .elb { font-weight: 600; }
  #sec-map .map-empty { position: absolute; left: 0; right: 0; top: 16px; text-align: center; color: var(--muted); font-size: 0.95rem; pointer-events: none; }
  #sec-map .map-empty[hidden] { display: none; }
  #sec-map .cap { font-size: 11px; letter-spacing: 0.09em; text-transform: uppercase; fill: var(--faint); font-weight: 600; transition: opacity .4s; }
  #sec-map .me { fill: none; stroke-linecap: butt; transition: opacity .5s, stroke-width .5s; }
  #sec-map .me.ent, #sec-map .me.exit { opacity: 0 !important; }
  #sec-map .mn { cursor: pointer; outline: none; transition: transform .5s ease, opacity .5s ease; }
  #sec-map .mn.ent, #sec-map .mn.exit { opacity: 0 !important; }
  /* a box born this frame must not animate its parts. Name the parts: one ".ent *" rule makes Chrome restyle the whole subtree of every
     element that loses .ent (all ~5,700 stick figure elements when they fade in). A new transition inside .mn goes in this list. */
  #sec-map .mn.ent, #sec-map .mn.ent :is(.bg, .halo, .hatch, .stripe, .tx, .prog, .ptrack, .track, .seg, .mchair) { transition: none !important; }
  #sec-map .mn .bg { fill: var(--panel); stroke: var(--line); stroke-width: 1; transition: width .5s, height .5s, stroke .3s, fill .3s; }
  #sec-map .mn:hover .bg { stroke: var(--faint); }
  #sec-map .mn:focus-visible .bg { stroke: var(--accent); stroke-width: 2; }
  #sec-map .mn .halo { fill: none; stroke: transparent; stroke-width: 3; opacity: 0; transition: width .5s, height .5s; pointer-events: none; }
  #sec-map .mn .hatch { fill: url(#map-hatch); opacity: 0.55; display: none; pointer-events: none; transition: width .5s, height .5s; }
  #sec-map .mn .stripe { transition: height .5s; fill: var(--hue); }
  #sec-map .mn .tx { transition: transform .5s ease; }
  #sec-map .mn .t1 { font-size: 13px; font-weight: 600; fill: color-mix(in srgb, var(--hue, var(--ink)) 55%, var(--ink)); }   /* the card's own colour, pulled toward the text colour so it reads in both themes */
  #sec-map .mn.sh-gauge .t1 { fill: var(--ink); }   /* the machine is nobody's: its gauges stay neutral */
  #sec-map .mn .t2 { font-size: 11px; fill: var(--muted); }
  #sec-map .mn .prog { fill: var(--hue); transition: width .5s; pointer-events: none; display: none; }
  /* track: ink-tinted so it shows on both the light and dark box fills (--soft alone is nearly invisible) */
  #sec-map .mn .ptrack { fill: color-mix(in srgb, var(--ink) 16%, var(--panel)); transition: width .5s; pointer-events: none; display: none; }
  #sec-map .mn .track { fill: var(--soft); stroke: var(--line); stroke-width: 1; transition: width .5s, height .5s; display: none; }
  #sec-map .mn .seg { stroke: var(--panel); stroke-width: 0.8; transition: transform .5s ease, width .5s ease, height .5s ease, opacity .4s; }
  #sec-map .mn .seg.ent, #sec-map .mn .seg.exit { opacity: 0 !important; }
  #sec-map .mn .seg.ov { stroke: none; }
  #sec-map .mn .dot, #sec-map .mn .ul { display: none; }
  #sec-map .mn .gx, #sec-map .mn .gp { display: none; }
  /* shapes */
  #sec-map .mn.sh-ptag .bg { fill: transparent; stroke: none; }
  #sec-map .mn.sh-ptag .stripe, #sec-map .mn.sh-gauge .stripe, #sec-map .mn.sh-agent .stripe { display: none; }   /* agents: the outline already carries the hue */
  #sec-map .mn.sh-chip .t1 { font-size: 11px; }
  /* agent state figures */
  #sec-map .mfig { pointer-events: none; color: var(--muted); }
  #sec-map .mfig * { fill: none; stroke: currentColor; stroke-width: 1.3; stroke-linecap: round; stroke-linejoin: round; }
  #sec-map .mfig .fh { fill: var(--panel); }
  #sec-map .mfig .fe circle, #sec-map .mfig .fg circle, #sec-map .mfig .fd { fill: currentColor; stroke: none; }
  #sec-map .mfig .fz { fill: currentColor; stroke: none; font: 700 5px system-ui, sans-serif; }
  #sec-map .mfig.f-working, #sec-map .mfig.f-wait { color: var(--ink); }
  #sec-map .mfig.f-needs { color: var(--queue); }
  #sec-map .mfig.f-gravefail { color: var(--bad); }
  #sec-map .mfig .fgr { stroke: var(--ok, #3a9a4a); stroke-width: 1; }
  #sec-map .mfig.f-compact { color: var(--accent); }
  #sec-map .mfig .fsl { animation: mapsql 1.4s ease-in-out infinite; }
  #sec-map .mfig .fsr { animation: mapsqr 1.4s ease-in-out infinite; }
  @keyframes mapsql { 0%, 100% { transform: translateX(0); } 50% { transform: translateX(1.6px); } }
  @keyframes mapsqr { 0%, 100% { transform: translateX(0); } 50% { transform: translateX(-1.6px); } }
  #sec-map .mfig.f-failed { color: var(--bad); }
  #sec-map .mfig.f-term { color: var(--ink); }
  #sec-map .mfig .fc { animation: mapcursor 1s steps(1) infinite; }
  @keyframes mapcursor { 50% { opacity: 0; } }
  #sec-map .mfig .z1 { animation: mapz 2.6s ease-in-out infinite; }
  #sec-map .mfig .z2 { animation: mapz 2.6s ease-in-out 1.3s infinite; }
  #sec-map .mfig .ft { animation: maptype 1.1s steps(4) infinite; transform-box: fill-box; transform-origin: left; }
  #sec-map .mfig .t2 { animation-delay: 0.55s; }
  #sec-map .mfig .fg { animation: mapglance 3.2s ease-in-out infinite; }
  #sec-map .mfig .fhg { animation: mapflip 3.2s ease-in-out infinite; transform-box: fill-box; transform-origin: center; }
  #sec-map .mfig .fw { animation: mapwave 1.2s ease-in-out infinite; transform-origin: 3.4px 4.2px; }
  #sec-map .mfig .fwm { stroke-width: 0.9; }
  #sec-map .mfig .fe { animation: mapblink 4s infinite; transform-box: fill-box; transform-origin: center; }
  @keyframes mapz { 0% { opacity: 0; transform: translate(0, 2px); } 30%, 70% { opacity: 1; } 100% { opacity: 0; transform: translate(1.5px, -3px); } }
  @keyframes maptype { 0% { transform: scaleX(0.2); } 100% { transform: scaleX(1); } }
  @keyframes mapglance { 0%, 30% { transform: translateX(0); } 40%, 60% { transform: translateX(1.4px); } 70%, 100% { transform: translateX(0); } }
  @keyframes mapflip { 0%, 80% { transform: rotate(0); } 100% { transform: rotate(180deg); } }
  @keyframes mapwave { 0%, 100% { transform: rotate(-12deg); } 50% { transform: rotate(14deg); } }
  @keyframes mapblink { 0%, 94%, 100% { transform: scaleY(1); } 97% { transform: scaleY(0.1); } }
  #sec-map .mfig .fdisc { stroke: none; }
  #sec-map .mfig .d-run { fill: var(--run); } #sec-map .mfig .d-stop { fill: var(--stop); } #sec-map .mfig .d-queue { fill: var(--queue); }
  #sec-map .mfig .d-ok { fill: var(--ok); } #sec-map .mfig .d-bad { fill: var(--bad); } #sec-map .mfig .d-idle { fill: var(--idle); stroke: var(--line); stroke-width: 1; }
  #sec-map .mfig .fw2 circle { fill: #fff; stroke: none; }
  #sec-map .mfig .fl { stroke: #fff; stroke-width: 1.8; fill: none; }
  #sec-map .mfig circle.fl { fill: #fff; stroke: none; }
  #sec-map .mfig .fl.fmut { stroke: var(--muted); }
  #sec-map .mfig .fz { font: 700 7px system-ui, sans-serif; fill: var(--muted); }
  #sec-map .mfig .fhe { fill: #fff; stroke: none; }
  #sec-map .mfig .ftg { fill: #ff8a9a; stroke: #fff; stroke-width: 0.7; }
  #sec-map .mfig .fpen { animation: mappen 0.6s ease-in-out infinite alternate; }
  #sec-map .mfig .fpw { fill: #f3d6a4; stroke: #6b4a1f; stroke-width: 0.4; stroke-linejoin: round; }
  #sec-map .mfig .fpl { fill: #333; }
  #sec-map .mfig .fpb { fill: #f6b915; stroke: #8a6200; stroke-width: 0.4; }
  #sec-map .mfig .fpe { fill: #ff8a9a; stroke: #a8475a; stroke-width: 0.4; }
  @keyframes mappen { from { transform: rotate(-10deg) translateX(-0.5px); } to { transform: rotate(10deg) translateX(0.5px); } }
  #sec-map .mfig .fbob { animation: mapbob 1.6s ease-in-out infinite; }
  @keyframes mapbob { 0%, 100% { transform: translateY(0); } 50% { transform: translateY(-1.5px); } }
  @media (prefers-reduced-motion: reduce) { #sec-map .mfig * { animation: none !important; } #sec-map .mfig .fz { opacity: 1; } }
  /* stick figure: an agent waiting for a job, sitting on the top edge of that job's box (agent colour); legs swing in phase */
  #sec-map .mws { cursor: pointer; outline: none; transition: transform .7s ease, opacity .5s ease; }
  #sec-map .mdesk { pointer-events: none; }
  /* away at a job: the chair is pushed in under the desk (and pulled out again on return), on the figures' 12.5 fps beat */
  #sec-map .mdesk .mchair { transition: transform .64s steps(8, end); }
  #sec-map .mdesk.tuck .mchair { transform: translateX(5.6px); }
  #sec-map .mdesk path, #sec-map .mws .mdk { fill: none; stroke: var(--muted); stroke-width: .9; stroke-linecap: round; stroke-linejoin: round; }
  #sec-map .mdesk .mdt { stroke: var(--ink); stroke-width: 1.5; opacity: .75; }
  #sec-map .mws.ent, #sec-map .mws.exit { opacity: 0 !important; }
  #sec-map .mws.ent { transition: none !important; }   /* nothing inside a figure has a transition */
  #sec-map .mws .hit { fill: transparent; }
  #sec-map .mws.incard { pointer-events: none; }   /* a figure at its desk does what its card does: the card takes the tap */
  #sec-map .mws .fl { fill: none; stroke: var(--c); stroke-width: 1.7; stroke-linecap: round; stroke-linejoin: round; }
  #sec-map .mws .hd { fill: var(--c); stroke: none; }
  #sec-map .mws .ey { fill: #fff; stroke: rgba(0,0,0,.3); stroke-width: .25; }
  #sec-map .mws .mo { fill: none; stroke: #fff; stroke-width: .65; stroke-linecap: round; }
  #sec-map .mws:hover .hd, #sec-map .mws:focus-visible .hd { filter: brightness(1.15); }
  #sec-map .mws .mt { font-size: 11px; font-weight: 600; fill: var(--muted); }
  #sec-map .mws .fch { fill: none; stroke: var(--muted); stroke-width: .5; opacity: .7; }
  #sec-map .mws .fbar { fill: none; stroke: var(--muted); stroke-width: 1; stroke-linecap: round; }
  #sec-map .mws .zz { font: 700 5px system-ui, sans-serif; fill: var(--muted); }
  #sec-map .mhsep { stroke: var(--line); stroke-width: 1; }
  #sec-map .mhr .t2 { fill: var(--muted); }
  #sec-map .mhr.run .t2 { fill: var(--ink); font-weight: 600; }
  #sec-map .mhr.fail .t2 { fill: var(--bad); }
  #sec-map .mhr.fin { opacity: 0.7; }
  #sec-map .mopen { cursor: pointer; }
  #sec-map .mopen line { stroke: #D97757; stroke-width: 2.1; stroke-linecap: round; }
  #sec-map .mopen .hit { fill: transparent; }
  #sec-map .msk .pip { fill: color-mix(in srgb, var(--hue, var(--ink)) 55%, var(--ink)); }
  #sec-map .msk .hit { fill: transparent; }
  #sec-map .msr { cursor: pointer; }
  #sec-map .mskp .pbg { fill: var(--panel); stroke: var(--muted); stroke-width: 1; stroke-dasharray: 4 3; filter: drop-shadow(0 2px 6px rgba(0, 0, 0, .18)); }
  #sec-map .mskp .pnotch { fill: var(--panel); stroke: var(--muted); stroke-width: 1; }
  #sec-map .mskp .stripe { fill: var(--hue); }
  #sec-map .mskp .hit { fill: transparent; }
  #sec-map .mskp .t1 { font-size: 11px; font-weight: 600; fill: color-mix(in srgb, var(--hue, var(--ink)) 55%, var(--ink)); }
  #sec-map .mskp .t2 { font-size: 11px; fill: var(--muted); }
  @media (hover: hover) { #sec-map .mskp .msr:hover .hit { fill: color-mix(in srgb, var(--hue) 10%, transparent); } }
  #sec-map .mskp .msr:focus-visible .hit { fill: color-mix(in srgb, var(--hue) 14%, transparent); }
  @media (hover: hover) { #sec-map .mopen:not(.clicked):hover .hit { fill: color-mix(in srgb, #D97757 14%, transparent); } }
  #sec-map .mopen:focus-visible .hit { fill: color-mix(in srgb, #D97757 14%, transparent); }
  #sec-map .chev { fill: none; stroke: var(--muted); stroke-width: 1.5; stroke-linecap: round; stroke-linejoin: round; pointer-events: none; }
  #sec-map .mn.sh-ptag .dot { display: block; fill: var(--hue); }   /* no underline: the name itself carries the colour */
  #sec-map .mn.sh-ptag .dot { stroke: none; } #sec-map .mn.sh-ptag:hover .t1 { text-decoration: underline; }   /* still tappable: underlined on hover */
  #sec-map .mn.sh-ptag .t1 { font-size: 13px; }
  #sec-map .mn.sh-gauge .bg { fill: var(--panel); }
  #sec-map .mn.sh-gauge .track { display: block; }
  #sec-map .mn.sh-job .prog, #sec-map .mn.sh-shell .prog { display: block; }   /* draw() hides prog + ptrack when there is no fraction */
  #sec-map .mn.outside .hatch { display: block; }
  /* state: border style and motion, never hue (hue only tints the running border and halo) */
  #sec-map .mn.idle .bg { stroke-width: 1; }
  #sec-map .mn.idle .t1 { fill: var(--muted); }
  #sec-map .mn.idle > .tx, #sec-map .mn.idle > .stripe { opacity: 0.8; }   /* fade the content, never the box: boxes stay opaque so bands cannot show through */
  #sec-map .mn.working .bg { stroke: color-mix(in srgb, var(--hue) 70%, var(--line)); stroke-width: 2; }
  #sec-map .mn.working .halo { stroke: var(--hue); animation: mappulse 2.4s ease-in-out infinite; }
  #sec-map .mn.wait .bg, #sec-map .mn.paused .bg { stroke-dasharray: 4 3; stroke: var(--muted); }
  #sec-map .mn.paused .gp { display: block; fill: var(--muted); }
  #sec-map .mn.done > .tx, #sec-map .mn.done > .stripe, #sec-map .mn.done > .glyph { opacity: 0.45; }
  #sec-map .mn.done .bg { stroke-opacity: 0.45; }
  /* the two reserved alarm colours */
  #sec-map .mn.needs .bg { stroke: var(--queue); stroke-width: 2; fill: color-mix(in srgb, var(--queue) 14%, var(--panel)); }
  #sec-map .mn.needs .halo { stroke: var(--queue); animation: mapglow 2.8s ease-in-out infinite; }
  #sec-map .mn.needs .t2 { fill: var(--queue); font-weight: 600; }
  #sec-map .mn.cmpdue .t2 { fill: var(--queue); font-weight: 600; }
  #sec-map .mn.needs .t1 { font-weight: 700; }
  #sec-map .mn.failed .bg { stroke: var(--bad); stroke-width: 2; }
  #sec-map .mn.failed .t2 { fill: var(--bad); font-weight: 600; }
  #sec-map .mn.failed .gx { display: block; stroke: var(--bad); stroke-width: 2; stroke-linecap: round; fill: none; }
  #sec-map .mn.checkno .bg { stroke: var(--muted); stroke-width: 1.5; }
  #sec-map .mn.setup .bg { stroke: var(--stop); stroke-width: 2; }
  #sec-map .mn.sh-ptag > .tx { opacity: 1; }
  #sec-map .mn.sh-ptag .t1 { fill: color-mix(in srgb, var(--hue, var(--ink)) 55%, var(--ink)); }   /* project names in their colour, like the cards */
  #sec-map .mn.outside .bg { stroke-dasharray: none; stroke: var(--line); }
  @keyframes mappulse { 0%, 100% { opacity: 0.08; } 50% { opacity: 0.7; } }
  @keyframes mapglow { 0%, 100% { opacity: 0.3; } 50% { opacity: 1; } }
  @media (prefers-reduced-motion: reduce) {
    #sec-map .mn.working .halo, #sec-map .mn.needs .halo { animation: none; }
    #sec-map .mn.working .halo { opacity: 0.4; }
    #sec-map .mn.needs .halo { opacity: 0.8; }
  }
  /* legend */
  #sec-map .mapkey { margin-top: 16px; }
  @media (max-width: 719px) { #sec-map .mapkey { margin-top: 4px; } }
  #sec-map .mapkey summary { cursor: pointer; font-size: 0.8rem; color: var(--muted); padding: 4px 2px; min-height: 44px; display: flex; align-items: center; gap: 6px; }
  #sec-map .mapkey-g { margin: 16px 4px 0; }
  #sec-map .mapkey-g h4 { margin: 0 0 8px; font-size: 11px; letter-spacing: 0.09em; text-transform: uppercase; color: var(--faint); font-weight: 600; }
  #sec-map .maplegend { display: grid; grid-template-columns: repeat(auto-fill, minmax(158px, 1fr)); gap: 8px 12px; margin: 0; padding: 0; list-style: none; font-size: 0.78rem; color: var(--muted); }
  #sec-map .maplegend li { display: flex; align-items: center; gap: 8px; min-width: 0; line-height: 1.25; }
  #sec-map .maplegend svg { flex: none; width: 32px; height: 18px; overflow: visible; }
  #sec-map .lg-b { fill: var(--panel); stroke: var(--muted); stroke-width: 1.3; }`;
  // Stick figure: an agent waiting for a job. It runs a restless loop of FIGP seconds made of short acts (3-6 s). Every act is its own
  // "view" group (only one is visible at a time, they swap behind a quick squash of the whole figure), so the figure seems to turn:
  //   0-3.5 front, sitting, legs swinging | 3.5-6.5 side, foot tap | 6.5-10 side, lies back, arms flopping |
  //   10-13 back, scratches its head | 13-17 front, stands and stretches | 17-19.5 front, sits down, shifts its weight |
  //   19.5-24 side, sits and swings its legs | then the exercise and games block: push-ups, jumping jacks, hopscotch along chalk
  //   squares, pull-ups on a little bar, juggling three balls, cartwheels, tree pose, a dance, and a nap with floating z's.
  // The first acts are driven by joint keyframes (rotations about each joint); the later ones are flip-books of poses drawn from
  // joint positions (pose() below, two-segment limbs solved with a little IK) plus smooth wrappers (hops, cartwheels, swaying).
  // Each figure runs the loop at its own pace and starting point (seeded by the agent id), so figures on one box never move in lockstep.
  // Everything stays inside the figure's own slot (about 11.5 units either side, FIG_HEAD above the box). Reduced motion: one static front sit.
  //   [seconds, degrees] (tz: [px, px], turn: scale, views and flip-book frames: opacity)
  const FIGP = 64;
  const osc = (t0, t1, per, a, b) => { const o = []; let k = 0; for (let t = t0; t <= t1 + 1e-6; t += per / 2, k++) o.push([+t.toFixed(2), k % 2 ? b : a]); return o; };
  const VIEWS = {
    vF: [[0, 3.5], [13, 19.5]], vS: [[3.5, 10], [19.5, 24]], vB: [[10, 13]],
    vPu: [[24, 28.5]], vJj: [[28.5, 32.5]], vHo: [[32.5, 37.5]], vPl: [[37.5, 42.5]], vJg: [[42.5, 47]], vCw: [[47, 50.5]], vTr: [[50.5, 55]], vDa: [[55, 59]], vNp: [[59, 64]],
  };
  const TURNS = [3.5, 10, 13, 19.5, 24, 28.5, 32.5, 37.5, 42.5, 47, 50.5, 55, 59];
  const turnK = [[0, 0.1], [0.2, 1]];
  for (const b of TURNS) turnK.push([b - 0.2, 1], [b, 0.1], [b + 0.2, 1]);
  turnK.push([FIGP - 0.2, 1], [FIGP, 0.1]);
  const viewK = (iv) => { const o = []; iv.forEach(([s, e]) => { o.push([s, 1]); if (e < FIGP) o.push([e, 0]); }); if (iv[0][0] > 0) o.unshift([0, 0]); o.push([FIGP, o[o.length - 1][1]]); return o; };
  // joint: [transform-origin, rest angle] (the rest pose is the front-facing sit, all that shows under reduced motion)
  const FJ = {
    sS: ["4px -1.2px", 90], sT: ["0px -1.2px", 0], sAU: ["0px -9.4px", -20], sAF: ["0px -6.1px", -55], sBU: ["0px -9.4px", 10], sBF: ["0px -6.1px", -35],
    fT: ["0px -1.2px", 0], fLL: ["-1.5px -1.2px", 0], fLR: ["1.5px -1.2px", 0], fAU1: ["-0.7px -9.4px", 25], fAF1: ["-0.7px -6.1px", 15], fAU2: ["0.7px -9.4px", -25], fAF2: ["0.7px -6.1px", -15],
    bT: ["0px -1.2px", 0], bAU1: ["-0.7px -9.4px", 25], bAF1: ["-0.7px -6.1px", 15], bAU2: ["0.7px -9.4px", -25], bAF2: ["0.7px -6.1px", -15],
    tzJj: ["0px 0px", 0], tzHo: ["0px 0px", 0], tzCw: ["0px 0px", 0], tzDa: ["0px 0px", 0], tzZ1: ["0px 0px", 0], tzZ2: ["0px 0px", 0], tzZ3: ["0px 0px", 0],
    rtCw: ["0px -10.5px", 0], rtTr: ["0px 0px", 0], rtJg: ["0px 0px", 0],
  };
  const FIGK = {
    turn: turnK, vF: viewK(VIEWS.vF), vS: viewK(VIEWS.vS), vB: viewK(VIEWS.vB),
    fLift: [[0, 0], [13.2, 0], [13.9, -4.2], [16.4, -4.2], [17.1, 0], [24, 0]],
    fT: [[0, 0], [17.4, 0], [17.9, -4], [18.7, 4], [19.5, 0], [24, 0]],
    fLL: [...osc(0, 3.5, 0.9, -4, 16), [4.5, 0], [17.1, 0], ...osc(17.4, 19.5, 1.6, -5, 12), [24, 0]],
    fLR: [...osc(0, 3.5, 0.9, 16, -4), [4.5, 0], [17.1, 0], ...osc(17.4, 19.5, 1.6, 12, -5), [24, 0]],
    fAU1: [[0, 25], [1.75, 35], [3.5, 25], [13.8, 25], [14.5, 150], [15.3, 160], [16.1, 148], [17.1, 25], [24, 25]],
    fAF1: [[0, 15], [13.8, 15], [14.5, 8], [16.1, 8], [17.1, 15], [24, 15]],
    fAU2: [[0, -25], [1.75, -35], [3.5, -25], [13.8, -25], [14.5, -150], [15.3, -158], [16.1, -148], [17.1, -25], [24, -25]],
    fAF2: [[0, -15], [13.8, -15], [14.5, -8], [16.1, -8], [17.1, -15], [24, -15]],
    bT: [[0, 0], [10, 0], [10.8, 3], [11.6, -3], [12.4, 2], [13, 0], [24, 0]],
    bAU2: [[0, -25], [10, -25], [10.6, -165], [12.4, -165], [13, -25], [24, -25]],
    bAF2: [[0, -15], [10, -15], [10.6, -40], ...osc(10.9, 12.3, 0.4, -58, -26), [13, -15], [24, -15]],
    sT: [[0, 0], [6.5, 0], [7.6, -88], [9.3, -88], [10, 0], [24, 0]],
    sS: [[0, 103], [3.5, 103], ...osc(4, 6, 0.8, 92, 103), [6.5, 100], [7.6, 0], [9.3, 0], [10, 90], [19.5, 90], ...osc(20.1, 23.3, 1.3, 78, 103), [24, 103]],
    sAU: [[0, -20], [6.5, -20], [7.6, 92], [8.3, 84], [9, 95], [9.5, 88], [10.2, -20], [24, -20]],
    sAF: [[0, -55], [6.5, -55], [7.6, 10], [8.3, 22], [9, 6], [9.5, 16], [10.2, -55], [24, -55]],
    sBU: [[0, 10], [6.5, 10], [7.6, 85], [8.6, 95], [9.5, 82], [10.2, 10], [24, 10]],
    sBF: [[0, -35], [6.5, -35], [7.6, 20], [8.6, 8], [10.2, -35], [24, -35]],
  };
  for (const [nm, pts] of Object.entries(FIGK)) if (pts[pts.length - 1][0] === 24) pts.push([FIGP, pts[pts.length - 1][1]]);   // the first acts end at 24 s and hold their rest pose for the others
  for (const [nm, iv] of Object.entries(VIEWS)) if (nm !== "vF" && nm !== "vS" && nm !== "vB") FIGK[nm] = viewK(iv);

  // --- the exercise and games block: poses from joint positions (x right, y down, the box top is y = 0, the figure sits at x = 0) ---
  const D2R = Math.PI / 180, f2 = (v) => +v.toFixed(2);
  const rot = (x, y, a) => { const c = Math.cos(a * D2R), s = Math.sin(a * D2R); return [x * c - y * s, x * s + y * c]; };
  const SCORE = { L: (p) => -p[0], R: (p) => p[0], U: (p) => -p[1], D: (p) => p[1] };
  // two-segment limb from root: {a: [angle1, angle2]} (0 = down, 90 = right, 180 = up) or {h: hand/foot point, e: which way the elbow/knee points}
  const limb = (r, sp, l1, l2) => {
    if (sp.a) { const m = [r[0] + l1 * Math.sin(sp.a[0] * D2R), r[1] + l1 * Math.cos(sp.a[0] * D2R)]; return [m, [m[0] + l2 * Math.sin(sp.a[1] * D2R), m[1] + l2 * Math.cos(sp.a[1] * D2R)]]; }
    const dx = sp.h[0] - r[0], dy = sp.h[1] - r[1], d = Math.hypot(dx, dy) || 1e-6, ux = dx / d, uy = dy / d;
    if (d >= l1 + l2 - 1e-6) return [[r[0] + ux * l1, r[1] + uy * l1], [r[0] + ux * (l1 + l2), r[1] + uy * (l1 + l2)]];
    const a = (l1 * l1 - l2 * l2 + d * d) / (2 * d), h = Math.sqrt(Math.max(0, l1 * l1 - a * a));
    const c = [1, -1].map((b) => [r[0] + ux * a + uy * h * b, r[1] + uy * a - ux * h * b]);
    const sc = SCORE[sp.e || "D"];
    return [sc(c[0]) >= sc(c[1]) ? c[0] : c[1], sp.h];
  };
  const FACES = {
    f: { e: [[-1.1, -0.6], [1.1, -0.6]], m: [[-0.9, 1.4], [0.9, 1.4]] },
    r: { e: [[-1, -0.7], [1.3, -0.7]], m: [[-0.9, 1.3], [1.4, 1.3]] },
    z: { l: [[[-1.9, -0.4], [-0.5, -0.4]], [[0.5, -0.4], [1.9, -0.4]]], m: [[-0.7, 1.5], [0.7, 1.5]] },
  };
  // o: hip [x, y], tl (torso lean, degrees clockwise from upright), legs / arms (up to two limb specs each), head (centre override), ll / al (leg / arm segment length),
  //    ha (head tilt), face (f / r / z), m (-1 mirrors the whole pose)
  const pose = (o) => {
    const m = o.m || 1, tl = o.tl || 0, hip = o.hip;
    const ax = (y) => { const [x, yy] = rot(0, y, tl); return [hip[0] + x, hip[1] + yy]; };
    const S = ax(-8.2), N = ax(-10.1), C = o.head || ax(-13), ha = o.ha != null ? o.ha : tl;
    const q = ([x, y]) => `${f2(m * x)} ${f2(y)}`, seg = (pts) => `<path class="fl" d="M${pts.map(q).join("L")}"/>`;
    let s = "";
    if (!o.armsOnly) {
      for (const l of o.legs || []) { const [k, f] = limb(hip, l, o.ll || 2.7, o.ll || 2.7); s += seg([hip, k, f]); }
      s += seg([hip, N]);
    }
    if (o.tie) { const T = ([x, y]) => { const [rx, ry] = rot(x, y, tl); return [hip[0] + rx, hip[1] + ry]; }; s += `<path class="ftie" d="M${[[0.3, -9.9], [1.8, -8.5], [0.9, -4.6], [0, -8.4]].map((v) => q(T(v))).join("L")}Z"/>`; }
    for (const a of o.arms || []) { const [e, h] = limb(S, a, o.al || 3.2, o.al || 3.1); s += seg([S, e, h]); }
    if (o.armsOnly) return s;
    s += `<circle class="hd" cx="${f2(m * C[0])}" cy="${f2(C[1])}" r="3.3"/>`;
    const fc = FACES[o.face || "f"], at = ([x, y]) => { const [rx, ry] = rot(x, y, ha); return [C[0] + rx, C[1] + ry]; };
    if (fc.e) for (const p of fc.e) s += `<circle class="ey" cx="${f2(m * at(p)[0])}" cy="${f2(at(p)[1])}" r="0.65"/>`;
    if (fc.l) for (const l of fc.l) s += `<path class="mo" d="M${l.map((p) => q(at(p))).join("L")}"/>`;
    s += `<path class="mo" d="M${fc.m.map((p) => q(at(p))).join("L")}"/>`;
    if (o.visor) { const V = (x, y) => q(at([x, y])); s += `<path class="fvis" d="M${V(-3.2, -1.7)}Q${V(0, -4.3)} ${V(3.2, -1.7)}L${V(5.2, -1.5)}L${V(3.3, -0.8)}Q${V(0, -2.5)} ${V(-3.2, -0.8)}Z"/>`; }
    return s;
  };
  const legsAt = (w, x0 = 0) => [{ h: [x0 - w, 0], e: "L" }, { h: [x0 + w, 0], e: "R" }];
  const hipAt = (w) => -Math.sqrt(5.4 * 5.4 - w * w);   // hip height of a figure standing with its feet 2w apart
  // flip-book: frames shown in turn (seq: [frame, seconds], repeated) during [t0, t1]; each frame is a group faded in with a step
  let fqN = 0;
  const book = (t0, t1, defs, seq) => {
    const iv = defs.map(() => []);
    let t = t0, k = 0;
    while (t < t1 - 1e-6) { const [i, d] = seq[k++ % seq.length], e = Math.min(t1, t + d); iv[i].push([f2(t), f2(e)]); t = e; }
    return defs.map((svg, i) => { if (!iv[i].length) return ""; const id = "fq" + fqN++; FIGK[id] = viewK(iv[i]); return `<g class="vv fa ${id}">${svg}</g>`; }).join("");
  };
  const wrapK = (pts, rest) => [[0, rest], ...pts, [FIGP, rest]];

  // push-ups (side view, facing right): feet fixed, hands fixed, the straight body tilts about the feet
  const pushup = (h) => {
    const F = [-9.5, 0], hx = 2.6, sx = F[0] + Math.sqrt(13.6 * 13.6 - h * h), dx = sx - F[0];
    const tl = Math.atan2(dx, h) / D2R, hip = [F[0] + dx / 13.6 * 5.4, F[1] - h / 13.6 * 5.4];
    return pose({ hip, tl, ha: tl - 50, face: "r", legs: [{ h: F, e: "D" }], arms: [{ h: [hx, 0], e: "L" }] });
  };
  const ACT_PU = `<g transform="scale(0.9)">${book(24, 28.5, [pushup(6.3), pushup(4.1), pushup(1.9)], [[0, 0.7], [1, 0.3], [2, 0.7], [1, 0.3]])}</g>`;
  // jumping jacks (front)
  const jj = (up) => up ? pose({ hip: [0, hipAt(3.2)], legs: legsAt(3.2), arms: [{ a: [-150, -160] }, { a: [150, 160] }] })
    : pose({ hip: [0, hipAt(1.4)], legs: legsAt(1.4), arms: [{ a: [-28, -20] }, { a: [28, 20] }] });
  FIGK.tzJj = wrapK((() => { const o = []; for (let t = 28.5; t < 32.5 - 1e-6; t += 0.5) o.push([f2(t), [0, 0]], [f2(t + 0.25), [0, -2.4]]); o.push([32.5, [0, 0]]); return o; })(), [0, 0]);
  const ACT_JJ = `<g class="fj fa tzJj">${book(28.5, 32.5, [jj(false), jj(true)], [[0, 0.5], [1, 0.5]])}</g>`;
  // hopscotch: chalk squares on the box top, hopping on one foot from square to square (hop 1 on the left foot, hop 2 on the right...)
  const hopL = (mm) => pose({ m: mm, hip: [0, -5.4], legs: [{ h: [0, 0], e: "L" }, { a: [60, 10] }], arms: [{ a: [-118, -100] }, { a: [118, 100] }] });
  { const o = [[32.5, [-4.5, 0]]], X = [-4.5, 0, 4.5, 0, -4.5]; for (let k = 0; k < 4; k++) { const s = 32.5 + 1.25 * k + 0.1; o.push([f2(s), [X[k], 0]], [f2(s + 0.42), [(X[k] + X[k + 1]) / 2, -3.6]], [f2(s + 0.85), [X[k + 1], 0]]); } FIGK.tzHo = wrapK(o, [-4.5, 0]); }
  const ACT_HO = `<path class="fch" d="M-6.8 0V-2.3H-2.6V0M-2 0V-2.3H2V0M2.6 0V-2.3H6.8V0"/>`
    + `<g class="fj fa tzHo">${book(32.5, 37.5, [hopL(1), hopL(-1)], [[0, 1.25], [1, 1.25]])}</g>`;
  // pull-ups on a little bar (front): the shoulders rise until the chin clears the bar
  const pull = (sy) => { const hy = sy + 8.2; return pose({ hip: [0, hy], legs: [{ h: [-1.2, hy + 3.4], e: "L" }, { h: [1.2, hy + 3.4], e: "R" }], arms: [{ h: [-2.8, -19], e: "L" }, { h: [2.8, -19], e: "R" }] }); };
  const ACT_PL = `<path class="fbar" d="M-8 0V-19M8 0V-19M-8 -19H8"/>` + book(37.5, 42.5, [pull(-13.4), pull(-15.2), pull(-17)], [[0, 0.8], [1, 0.4], [2, 0.8], [1, 0.4]]);
  // juggling: three balls on a flat orbit in front of the chest, the hands taking turns
  const jg = (mm) => pose({ m: mm, hip: [0, hipAt(1.4)], legs: legsAt(1.4), arms: [{ h: [-4.2, -11.5], e: "L" }, { h: [4.2, -8.6], e: "R" }] });
  { const o = [[0, 0], [42.5, 0], [47, 1080], [FIGP, 1080]]; FIGK.rtJg = o; }
  const BALLS = ["#f6b915", "#ff8a9a", "#6ec8ff"].map((c, i) => `<ellipse cx="${f2(7 * Math.cos(i * 2.0944))}" cy="${f2(7 * Math.sin(i * 2.0944))}" rx="1.4" ry="2.5" fill="${c}"/>`).join("");
  const ACT_JG = book(42.5, 47, [jg(1), jg(-1)], [[0, 0.45], [1, 0.45]]) + `<g transform="translate(0 -12) scale(1 0.55)"><g class="fj fa rtJg">${BALLS}</g></g>`;
  // cartwheels: a star pose rotating while it rolls a little to one side and back (smaller, so it stays inside its slot)
  { const o = [[47, [-1.5, 0]], [48.6, [1.5, 0]], [50.4, [-1.5, 0]]]; FIGK.tzCw = wrapK(o, [-1.5, 0]); FIGK.rtCw = wrapK([[47, 0], [47.1, 0], [48.6, 360], [48.9, 360], [50.4, 720]], 0); }
  const star = pose({ hip: [0, -5.4], legs: [{ a: [-24, -24] }, { a: [24, 24] }], arms: [{ a: [-135, -135] }, { a: [135, 135] }] });
  const ACT_CW = `<g transform="translate(0 -1) scale(0.72)"><g class="fj fa tzCw"><g class="fj fa rtCw">${star}</g></g></g>`;
  // tree pose: one foot on the other knee, arms overhead, a slow sway
  FIGK.rtTr = wrapK([[50.5, 0], [51.6, 3], [52.7, -3], [53.8, 3], [55, 0]], 0);
  const ACT_TR = `<g class="fj fa rtTr">` + pose({ hip: [0, -5.4], legs: [{ h: [0, 0], e: "L" }, { h: [0.3, -2.7], e: "R" }], arms: [{ a: [-95, -135] }, { a: [95, 135] }] }) + `</g>`;
  // dance: point right, shuffle, point left, shuffle, hands in the air
  const dn = (k) => {
    const w = 2.4, base = { legs: legsAt(w), hip: [0, hipAt(w)] };
    if (k === 0) return pose({ ...base, hip: [1.4, hipAt(w)], tl: 7, arms: [{ a: [-50, -30] }, { a: [150, 155] }] });
    if (k === 1) return pose({ ...base, arms: [{ a: [-42, -28] }, { a: [42, 28] }] });
    if (k === 2) return pose({ ...base, hip: [-1.4, hipAt(w)], tl: -7, arms: [{ a: [-150, -155] }, { a: [50, 30] }] });
    return pose({ hip: [0, hipAt(3)], legs: legsAt(3), arms: [{ a: [-165, -150] }, { a: [165, 150] }] });
  };
  FIGK.tzDa = wrapK((() => { const o = []; for (let t = 55; t < 59 - 1e-6; t += 0.4) o.push([f2(t), [0, 0]], [f2(t + 0.2), [0, -0.9]]); o.push([59, [0, 0]]); return o; })(), [0, 0]);
  const ACT_DA = `<g class="fj fa tzDa">${book(55, 59, [dn(0), dn(1), dn(2), dn(3)], [[0, 0.5], [1, 0.3], [2, 0.5], [1, 0.3], [3, 0.5], [1, 0.3]])}</g>`;
  // nap: flat on its back on the box top, eyes shut, z's drifting up
  const NAP = pose({ hip: [5, -1.7], tl: -90, head: [-8, -3.5], ha: -80, face: "z", legs: [{ a: [90, 115] }, { a: [92, 100] }], arms: [{ h: [1.6, -3.7], e: "U" }] });
  const ZS = [0, 0.8, 1.6].map((d, i) => {
    const cyc = 2.4, ty = [], op = [];
    for (let s = 59 + d; s < 64 - 1e-6; s += cyc) { ty.push([f2(s), [0, 0]], [f2(s + 1.9), [3, -7]], [f2(s + 1.95), [0, 0]]); op.push([f2(s), 0], [f2(s + 0.4), 1], [f2(s + 1.3), 1], [f2(s + 1.9), 0]); }
    FIGK["tzZ" + (i + 1)] = wrapK(ty, [0, 0]); FIGK["oZ" + (i + 1)] = wrapK(op, 0);
    return `<g class="fj fa tzZ${i + 1}"><text class="zz fa oZ${i + 1}" data-tiny="drawing" x="-7" y="-9">z</text></g>`;
  }).join("");
  const ACT_NP = NAP + ZS;

  // --- an agent's figure while it lives in its card (the waiting loop above is only for when it sits on a job): a short loop per state
  const CP = 4.8, CK = {};
  const cK = (iv) => { const o = []; iv.forEach(([a, e]) => { o.push([a, 1]); if (e < CP) o.push([e, 0]); }); if (iv[0][0] > 0) o.unshift([0, 0]); o.push([CP, o[o.length - 1][1]]); return o; };
  let cqN = 0;
  const cbook = (defs, seq) => {
    const iv = defs.map(() => []);
    let t = 0, k = 0;
    while (t < CP - 1e-6) { const [i, d] = seq[k++ % seq.length], e = Math.min(CP, t + d); iv[i].push([f2(t), f2(e)]); t = e; }
    return defs.map((svg, i) => { const id = "cf" + cqN++; CK[id] = cK(iv[i]); return `<g class="cf cfa${i ? "" : " cf0"} ${id}">${svg}</g>`; }).join("");
  };
  const cWrap = (pts) => [[0, [0, 0]], ...pts, [CP, [0, 0]]];
  const CZ = [[0, 1.6, 3.2], [0.8, 2.4]].map((starts, i) => {
    const ty = [], op = [];
    for (const t of starts) { ty.push([f2(t), [0, 0]], [f2(t + 1.3), [2, -6]], [f2(t + 1.35), [0, 0]]); op.push([f2(t), 0], [f2(t + 0.3), 1], [f2(t + 0.9), 1], [f2(t + 1.3), 0]); }
    CK["tzCz" + (i + 1)] = cWrap(ty); CK["oCz" + (i + 1)] = [[0, 0], ...op, [CP, 0]];
    FJ["tzCz" + (i + 1)] = ["0px 0px", 0];
    return `<g class="fj cfa tzCz${i + 1}"><text class="czz cfa oCz${i + 1}" data-tiny="drawing" x="${4 + i * 3}" y="${-14 - i * 2}">z</text></g>`;
  }).join("");
  // the desk scene (side view, the person faces right): chair left, desk right; the chair and desk themselves live in the card (see DESK),
  // the person and what is on the desk (laptop, papers) are drawn here
  const SEATED = { hip: [-3.5, -3.1], tl: 12, face: "r", legs: [{ a: [90, 5] }, { a: [92, 8] }] };
  const WEAR = { tie: true, visor: true };
  const LAPTOP = `<path class="fprop" d="M2.4 -6.5H6.9L7.7 -9.9"/>`;
  const typing = (d) => LAPTOP + pose({ ...SEATED, ...WEAR, arms: [{ h: [2.8 + d * 1.2, -7.1 - d * 0.5], e: "U" }, { h: [4.4 - d * 1.2, -7.6 + d * 0.5], e: "U" }] });
  const PILE = (n) => [0, 1, 2].slice(0, n).map((i) => `<rect class="fsheet" x="${5.6 - (i % 2) * 0.4}" y="${-7.5 - i * 1.1}" width="3.4" height="0.9"/>`).join("");
  const tidy = (d) => (d ? PILE(3) : PILE(2)) + pose({ ...SEATED, ...WEAR, arms: [{ h: d ? [4.3, -9.2] : [2.4, -7.2], e: "U" }, { h: d ? [3.6, -8.4] : [3.2, -7.2], e: "U" }] })
    + (d ? "" : `<rect class="fsheet" x="1.4" y="-8.3" width="3" height="0.9"/>`);
  // thinking (prompt sent, no tool used yet): chin on one hand, the other tapping by the laptop, and Claude's spinner
  // star growing and shrinking above the head (dot, 4, 6, 8 rays and back), like the CLI's own spinner
  const ponder = (d) => LAPTOP + pose({ ...SEATED, ...WEAR, tl: 16, arms: [{ h: [1.2, -13.6], e: "D" }, { h: d ? [3.4, -7.2] : [3.4, -7.9], e: "U" }] });
  const spark = (n, L) => n ? `<path class="fspk" d="${Array.from({ length: n }, (_, i) => { const a = Math.PI * 2 * i / n - Math.PI / 2; return `M${f2(5 + Math.cos(a) * 0.5)} ${f2(-22.4 + Math.sin(a) * 0.5)}l${f2(Math.cos(a) * L)} ${f2(Math.sin(a) * L)}`; }).join("")}"/>`
    : `<circle class="fspd" cx="5" cy="-22.4" r="0.6"/>`;
  const THINK = cbook([ponder(0), ponder(1)], [[0, 0.64], [1, 0.16], [0, 0.16], [1, 0.16]])
    + cbook([spark(0), spark(4, 1), spark(6, 1.4), spark(8, 1.8)], [[0, 0.24], [1, 0.16], [2, 0.16], [3, 0.4], [2, 0.16], [1, 0.16]]);
  const asleep = pose({ hip: [-3.5, -3.1], tl: 55, head: [6, -9.6], ha: 75, face: "z", legs: SEATED.legs, arms: [{ h: [7.6, -6.9], e: "U" }, { h: [5.4, -6.9], e: "U" }] });
  const wave = (u) => pose({ hip: [-1.5, hipAt(1.6)], legs: legsAt(1.6, -1.5), arms: [{ a: [-22, -12] }, u ? { a: [150, 172] } : { a: [128, 140] }] });
  // finished: leaning back with feet up on the desk and hands behind the head; a still picture
  const RELAX = pose({ hip: [-3, -3.3], tl: -28, ha: -12, face: "z", ll: 4.6, al: 5.6,
    legs: [{ h: [4.1, -7.8], e: "U" }, { h: [3.2, -7.8], e: "U" }], arms: [{ a: [146, -86] }, { a: [270, 142] }] });
  const CARD = `<g class="cv cvI">${asleep}${CZ}</g>`
    + `<g class="cv cvD">${RELAX}</g>`
    + `<g class="cv cvW">${cbook([typing(0), typing(1)], [[0, 0.2], [1, 0.2]])}</g>`
    + `<g class="cv cvC">${cbook([tidy(0), tidy(1)], [[0, 0.5], [1, 0.5]])}</g>`
    + `<g class="cv cvT">${THINK}</g>`
    + `<g class="cv cvN">${cbook([wave(true), wave(false)], [[0, 0.4], [1, 0.4]])}<text class="fexc" data-tiny="drawing" x="4.2" y="-15">!</text></g>`;
  // the desk and chair stay in the card
  const DESK = `<path class="mdk mchair" d="M-8 -9.8L-8.4 -2.3H-3M-8.4 -2.3V0M-4 -2.3V0"/><path class="mdt" d="M0.8 -6.2H11.4"/><path class="mdk" d="M2 -6.2V0M10.2 -6.2V0"/>`;
  const figTf = (nm, v) => /^tz/.test(nm) ? `transform: translate(${v[0]}px, ${v[1]}px)` : nm === "fLift" ? `transform: translateY(${v}px)` : nm === "turn" ? `transform: scaleX(${v})` : /^(v[A-Z]|fq\d|cf\d|o[ZC])/.test(nm) ? `opacity: ${v}` : `transform: rotate(${v}deg)`;
  const FPS = 12.5, STEPPED = /^(v[A-Z]|fq\d|cf\d)/;
  const kfs = (nm, pts, P) => pts.map(([t, v], i) => {
    const nx = pts[i + 1], n = nx && (STEPPED.test(nm) ? 0 : Math.max(1, Math.round((nx[0] - t) * FPS)));
    return `${(t / P * 100).toFixed(2)}% { ${figTf(nm, v)};${n ? ` animation-timing-function: steps(${n}, end);` : ""} }`;
  }).join(" ");
  const figCss = [
    `#sec-map .mws .fj, #sec-map .mws .turn { transform-box: view-box; }`, `#sec-map .mws .turn { transform-origin: 0px 0px; }`,
    `#sec-map .mws .vv { opacity: 0; } #sec-map .mws .vF { opacity: 1; } #sec-map .mws .vS, #sec-map .mws .vB { opacity: 0; }`,
    ...Object.entries(FJ).map(([k, [o, r]]) => `#sec-map .mws .${k} { transform-origin: ${o}; transform: rotate(${r}deg); }`),
    `@media (prefers-reduced-motion: no-preference) {`,
    `  #sec-map .mws .fj, #sec-map .mws .turn, #sec-map .mws .vF, #sec-map .mws .vS, #sec-map .mws .vB, #sec-map .mws .fa { animation-duration: var(--dur, ${FIGP}s); animation-iteration-count: infinite; animation-delay: var(--dl, 0s); animation-timing-function: ease-in-out; }`,
    `  #sec-map .mws .vF, #sec-map .mws .vS, #sec-map .mws .vB, #sec-map .mws .vv { animation-timing-function: step-end; }`,
    ...Object.keys(FIGK).map((k) => `  #sec-map .mws .${k} { animation-name: mws-${k}; }`),
    `  #sec-map .mws .rtJg { animation-timing-function: linear; }`, `}`,
    `@media (prefers-reduced-motion: reduce) { #sec-map .mws .vv, #sec-map .mws .zz { display: none; } #sec-map .mws { transition: none; } }`,
    `#sec-map .mws .cv { display: none; } #sec-map .mws.incard .turn { display: none; } #sec-map .mws.incard .msc { transform: scale(1.25); }`,
    `#sec-map .mws.incard.st-idle .cvI, #sec-map .mws.incard.st-done .cvD, #sec-map .mws.incard.st-work .cvW, #sec-map .mws.incard.st-compact .cvC, #sec-map .mws.incard.st-think .cvT, #sec-map .mws.incard.st-needs .cvN { display: inline; }`,
    `#sec-map .mws .cf { opacity: 0; } #sec-map .mws .cf0 { opacity: 1; } #sec-map .mws .czz { font: 700 5px system-ui, sans-serif; fill: var(--muted); opacity: 0; }`,
    `#sec-map .mws .ftie { fill: #c0392b; stroke: none; } #sec-map .mws .fvis { fill: #2e9d57; stroke: #17613a; stroke-width: .3; stroke-linejoin: round; }`,
    `#sec-map .mws .fprop { fill: none; stroke: var(--ink); stroke-width: .7; stroke-linecap: round; stroke-linejoin: round; } #sec-map .mws .fsheet { fill: var(--panel); stroke: var(--muted); stroke-width: .4; }`,
    `#sec-map .mws .fexc { font: 800 7px system-ui, sans-serif; fill: #e0564b; }`,
    `#sec-map .mws .fspk { fill: none; stroke: #d97757; stroke-width: .75; stroke-linecap: round; } #sec-map .mws .fspd { fill: #d97757; }`,
    `#sec-map .mws .flap { fill: var(--panel); stroke: var(--muted); stroke-width: .6; } #sec-map .mws .flog { fill: var(--muted); stroke: none; }`,
    `@media (prefers-reduced-motion: no-preference) {`,
    `  #sec-map .mws .cfa { animation-duration: ${CP}s; animation-iteration-count: infinite; animation-delay: var(--dl2, 0s); animation-timing-function: ease-in-out; } #sec-map .mws .cf { animation-timing-function: step-end; }`,
    ...Object.keys(CK).map((k) => `  #sec-map .mws .${k} { animation-name: mwc-${k}; }`),
    // No animation on a part that is not displayed (the job-side body of a figure in a card; every card scene but the shown one):
    // Chromium still makes one for each SVG element under a display: none group, and the Map's first style calculation pays for it.
    `  #sec-map .mws.incard .turn, #sec-map .mws.incard .turn *, #sec-map .mws:not(.incard) .cv *,`,
    `  #sec-map .mws:not(.st-idle) .cvI *, #sec-map .mws:not(.st-done) .cvD *, #sec-map .mws:not(.st-work) .cvW *, #sec-map .mws:not(.st-compact) .cvC *, #sec-map .mws:not(.st-think) .cvT *, #sec-map .mws:not(.st-needs) .cvN * { animation-name: none; }`, `}`,
    ...Object.entries(CK).map(([nm, pts]) => `@keyframes mwc-${nm} {${kfs(nm, pts, CP)}}`),
    ...Object.entries(FIGK).map(([nm, pts]) => `@keyframes mws-${nm} {${kfs(nm, pts, FIGP)}}`),
  ].join("\n");
  css.textContent += figCss;
  const limbJ = (cls, x) => `<g class="fj ${cls}U"><path class="fl" d="M${x} -9.4V-6.1"/><g class="fj ${cls}F"><path class="fl" d="M${x} -6.1V-3"/></g></g>`;
  const FIGSVG = `<rect class="hit" x="-18" y="-36" width="36" height="44"/><g class="mhop"><g class="msc"><g transform="scale(1.3)"><g class="turn">`
    // side view, facing right
    + `<g class="vS"><path class="fl" d="M0 -1.2H4"/><g class="fj sS"><path class="fl" d="M4 -1.2H8.2"/></g>`
    + `<g class="fj sT"><path class="fl" d="M0 -1.2V-11.3"/>`
    + `<g class="fj sBU"><path class="fl" d="M0 -9.4V-6.1"/><g class="fj sBF"><path class="fl" d="M0 -6.1V-3"/></g></g>`
    + `<circle class="hd" cx="0.4" cy="-14.2" r="3.1"/><circle class="ey" cx="-0.6" cy="-14.9" r="0.62"/><circle class="ey" cx="1.7" cy="-14.9" r="0.62"/><path class="mo" d="M-0.5 -12.9H1.8"/>`
    + `<g class="fj sAU"><path class="fl" d="M0 -9.4V-6.1"/><g class="fj sAF"><path class="fl" d="M0 -6.1V-3"/></g></g></g></g>`
    // front view: both legs dangling over the edge, both arms, two eyes
    + `<g class="vF"><g class="fj fLift"><g class="fj fLL"><path class="fl" d="M-1.5 -1.2V4.2"/></g><g class="fj fLR"><path class="fl" d="M1.5 -1.2V4.2"/></g>`
    + `<g class="fj fT"><path class="fl" d="M0 -1.2V-11.3"/>${limbJ("fA", 0.7).replace(/class="fj fAU"/, 'class="fj fAU2"').replace(/class="fj fAF"/, 'class="fj fAF2"')}`
    + `<circle class="hd" cx="0" cy="-14.2" r="3.3"/><circle class="ey" cx="-1.1" cy="-14.8" r="0.65"/><circle class="ey" cx="1.1" cy="-14.8" r="0.65"/><path class="mo" d="M-0.9 -12.8H0.9"/>`
    + `${limbJ("fA", -0.7).replace(/class="fj fAU"/, 'class="fj fAU1"').replace(/class="fj fAF"/, 'class="fj fAF1"')}</g></g></g>`
    // back view: no face
    + `<g class="vB"><g class="fj bT"><path class="fl" d="M0 -1.2V-11.3"/>${limbJ("bA", 0.7).replace(/class="fj bAU"/, 'class="fj bAU2"').replace(/class="fj bAF"/, 'class="fj bAF2"')}`
    + `<circle class="hd" cx="0" cy="-14.2" r="3.3"/>`
    + `${limbJ("bA", -0.7).replace(/class="fj bAU"/, 'class="fj bAU1"').replace(/class="fj bAF"/, 'class="fj bAF1"')}</g></g>`
    // the exercise and games block, one view per act
    + [["vPu", ACT_PU], ["vJj", ACT_JJ], ["vHo", ACT_HO], ["vPl", ACT_PL], ["vJg", ACT_JG], ["vCw", ACT_CW], ["vTr", ACT_TR], ["vDa", ACT_DA], ["vNp", ACT_NP]].map(([v, s]) => `<g class="vv fa ${v}">${s}</g>`).join("")
    + `</g>${CARD}</g></g></g>`;
  css.textContent += `
  /* Sessions map: one card per group of agents that share projects */
  #sec-map #sess-map { padding: 4px 2px 0; }
  #sec-map .sm-search { position: relative; margin: 2px 2px 6px; }
  #sec-map .sm-search[hidden] { display: none; }
  #sec-map .sm-search input { width: 100%; box-sizing: border-box; min-height: 40px; padding: 6px 40px 6px 14px; font: inherit; font-size: 16px; color: var(--ink); background: var(--panel); border: 1px solid var(--line); border-radius: 999px; }
  #sec-map .sm-search button { position: absolute; right: 2px; top: 0; width: 40px; height: 40px; border: 0; background: none; color: var(--muted); font-size: 22px; line-height: 1; cursor: pointer; }
  #sec-map .sm-search button[hidden] { display: none; }
  #sec-map #sess-map[hidden], #sec-map .mapbox[hidden], #sec-map .mapkey[hidden] { display: none; }
  #sec-map.sess-on #cl-map { display: none; }
  #sec-map .sl-list { display: flex; flex-direction: column; border-top: 1px solid var(--line); }
  #sec-map .sc { display: flex; align-items: center; gap: 10px; padding: 9px 4px 9px 6px; border-bottom: 1px solid var(--line); cursor: pointer; min-width: 0; color: var(--ink); }
  #sec-map .sc:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  #sec-map .sc .sd { flex: none; width: 10px; height: 10px; border-radius: 50%; border: 2px solid var(--faint); box-sizing: border-box; }
  #sec-map .sc:not(.idle) .sd { background: var(--c); border-color: var(--c); }
  #sec-map .sc.needs .sd { background: var(--queue); border-color: var(--queue); }
  #sec-map .sc .sb { flex: 1 1 0; min-width: 50%; display: flex; flex-direction: column; gap: 2px; }
  #sec-map .sc .sn { font-size: 15px; font-weight: 600; line-height: 1.25; overflow-wrap: break-word; }   /* the whole name, wrapped at words: the name is how a session is found */
  #sec-map .sc .ss { font-size: 13px; line-height: 1.3; color: var(--muted); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  #sec-map .sc .sg { flex: 0 1 auto; min-width: 0; max-width: 45%; display: flex; flex-wrap: wrap; justify-content: flex-end; gap: 0 .3em; margin: 0; font-size: 13px; line-height: 1.3; color: var(--muted); text-align: right; }
  #sec-map .sc .sg > span { white-space: nowrap; }
  #sec-map .sc .sg .sj { min-width: 0; max-width: 100%; overflow: hidden; text-overflow: ellipsis; }
  #sec-map .sc .aopen { flex: none; min-width: 0; min-height: 0; margin: -6px; padding: 6px; }   /* a 44 px target in the room of the 32 px mark */
  #sec-map .sc .aoi { width: 32px; height: 32px; padding: 0; justify-content: center; }
  #sec-map .sc .aoi svg { width: 16px; height: 16px; }
  #sec-map .sl-more { display: block; width: 100%; text-align: left; padding: 12px 6px; border: 0; background: none; color: var(--muted); font: inherit; font-size: 14px; cursor: pointer; }
  #sec-map .sm-none { padding: 12px 6px; color: var(--muted); }
  #sec-map .sml path { fill: none; stroke: var(--c); stroke-width: 1.5; opacity: 0.75; }
  #sec-map .sml path.weak { stroke-dasharray: 3 3; opacity: 0.55; }
  #sec-map .sml path.idle { stroke: var(--faint); opacity: 0.45; }
  #sec-map .sm-key { margin: 2px 2px 0; line-height: 1.3; font-size: 11px; color: var(--muted); }
  #sec-map .sm-none { margin: 20px 0; text-align: center; color: var(--muted); font-size: 0.95rem; }
`;
  document.head.appendChild(css);

  // ---------- skeleton (patterns: grey hatch = outside the job manager, light stripes = estimated share)
  const swatch = (inner) => `<svg viewBox="0 0 32 18" aria-hidden="true">${inner}</svg>`;
  const legend = [
    ["Boxes", [
      [`<rect class="lg-b" x="1" y="3" width="30" height="12" rx="6"/><rect x="7" y="6.5" width="3" height="5" rx="1.5" style="fill:var(--s1)"/>`, "Claude agent"],
      [`<rect class="lg-b" x="1" y="1" width="30" height="16" rx="5"/><path d="M5 9.5h22" style="stroke:var(--line)"/><path d="M8 13h16" style="stroke:var(--muted)" stroke-width="1.6" stroke-linecap="round"/>`, "Rows under an agent: its subagents and background tasks"],
      [`<rect class="lg-b" x="1" y="3" width="30" height="12" rx="2.5"/><rect x="1" y="4.5" width="3" height="9" rx="1" style="fill:var(--s1)"/>`, "Job"],
      [`<rect class="lg-b" x="1" y="3" width="30" height="12" rx="2.5" stroke-dasharray="4 3"/>`, "Dashed: jobs waiting or paused, one stack on the running job they follow (a dot per job; tap to list them), else a stack of their own"],
      [`<rect class="lg-b" x="1" y="8" width="30" height="9" rx="2.5"/><circle cx="23" cy="2.6" r="1.9" style="fill:var(--panel);stroke:var(--s1)" stroke-width="1.3"/><path d="M23 4.5V7.4H26.4V10.4" style="stroke:var(--s1)" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/>`, "Stick figure: an agent. It lives in its card and walks out onto the job it is waiting for (dashed spot left behind)"],
      [`<rect class="lg-b" x="1" y="5" width="7" height="8" rx="2"/><path class="chev" d="M10 6.5l3 2.5-3 2.5"/><rect class="lg-b" x="14" y="5" width="7" height="8" rx="2"/><path class="chev" d="M23 6.5l3 2.5-3 2.5"/><rect class="lg-b" x="27" y="5" width="5" height="8" rx="2"/>`, "1 → 2 → 3: runs in this order"],
      [`<rect class="lg-b" x="1" y="3" width="30" height="12" rx="6" opacity="0.45"/>`, "Faded: just finished"],
      [`<text x="16" y="13" text-anchor="middle" style="fill:var(--queue);font:600 11px sans-serif">12+</text>`, "Amber “Replace (N)” or “N compactions”: the session was auto-compacted N times (12 or more); start a fresh one"],
    ]],
    ["Lines", [
      [`<path d="M1 6H31" fill="none" style="stroke:var(--s1)" stroke-width="2" opacity="0.6"/><path d="M1 13H31" fill="none" style="stroke:var(--s1)" stroke-width="2" opacity="0.12"/>`, "Bright: running, faint: idle"],
      [`<path d="M1 5H31" style="stroke:var(--s1)" stroke-width="2" opacity="0.5" fill="none"/><path d="M1 12H31" style="stroke:var(--s1)" stroke-width="6" opacity="0.5" fill="none"/>`, "Width: share of the machine"],
      [`<rect x="1" y="4" width="30" height="10" rx="1" style="fill:var(--s1)" opacity="0.8"/><rect x="1" y="4" width="30" height="10" rx="1" style="fill:url(#map-est)"/>`, "Striped: estimate"],
      [`<rect x="1" y="3" width="30" height="12" rx="2" style="fill:url(#map-hatch);stroke:var(--faint)" stroke-width="1"/>`, "Hatched: outside the job manager"],
      [`<rect class="lg-b" x="1" y="3" width="30" height="12" rx="2.5"/><rect x="2" y="11.5" width="19" height="2.5" rx="1" style="fill:var(--s1)"/>`, "Bottom bar: progress"],
    ]],
    ["Colour", [
      [`<circle cx="5" cy="9" r="3.6" style="fill:var(--s1)"/><circle cx="16" cy="9" r="3.6" style="fill:var(--s3)"/><circle cx="27" cy="9" r="3.6" style="fill:var(--s7)"/>`, "Colour: which active agent (a project with one wears its colour); idle agents are grey"],
      [`<rect x="1" y="3" width="30" height="12" rx="6" style="fill:color-mix(in srgb, var(--queue) 16%, var(--panel));stroke:var(--queue)" stroke-width="2"/>`, "Amber: needs you"],
      [`<rect x="1" y="3" width="30" height="12" rx="2.5" style="fill:var(--panel);stroke:var(--bad)" stroke-width="2"/><path d="M22 6.5l5 5M27 6.5l-5 5" style="stroke:var(--bad)" stroke-width="2" stroke-linecap="round" fill="none"/>`, "Red: failed"],
    ]],
  ].map(([h, items]) => `<div class="mapkey-g"><h4>${h}</h4><ul class="maplegend" aria-label="${h}">${items.map(([s, t]) => `<li>${swatch(s)}<span>${t}</span></li>`).join("")}</ul></div>`).join("");

  sec.innerHTML = `<div class="sechead" style="display:none"><h2>Map</h2><span class="aside" id="map-aside"></span></div>
    <div class="mapbox" id="map-box"><div class="map-empty" id="map-empty" hidden>Nothing running</div>
      <svg class="mapsvg" id="map-svg" role="group" aria-label="Flow of work on this machine, from projects to the machine">
        <defs>
          <pattern id="map-hatch" width="6" height="6" patternUnits="userSpaceOnUse" patternTransform="rotate(45)"><rect width="6" height="6" style="fill:var(--faint)" opacity="0.18"/><line x1="0" y1="0" x2="0" y2="6" style="stroke:var(--faint)" stroke-width="1.8" opacity="0.75"/></pattern>
          <pattern id="map-est" width="6" height="6" patternUnits="userSpaceOnUse" patternTransform="rotate(45)"><line x1="0" y1="0" x2="0" y2="6" style="stroke:var(--panel)" stroke-width="2.6" opacity="0.65"/></pattern>
        </defs>
        <g id="map-bands-est"></g><g id="map-bands"></g><g id="map-edges"></g><g id="map-caps"></g><g id="map-nodes"></g><g id="map-figs"></g><g id="map-over"></g></svg>
      <svg class="mapends" id="map-ends" role="group" aria-label="Next hour: when running and queued jobs should finish" style="display:none"></svg></div>
    <div class="sm-search" id="sess-search" hidden><input id="sess-search-in" type="text" inputmode="search" enterkeyhint="search" autocomplete="off" autocapitalize="off" spellcheck="false" placeholder="Search sessions" aria-label="Search sessions by name, project or Now text"><button type="button" id="sess-search-clear" aria-label="Clear the search" hidden>&times;</button></div>
    <div id="sess-map" hidden></div>
    <details class="mapkey" id="map-key"><summary>What the shapes and colours mean</summary>${legend}</details>`;
  const keyEl = document.getElementById("map-key");
  try { keyEl.open = localStorage.getItem("map-key-open") === "1"; } catch (e) {}
  keyEl.addEventListener("toggle", () => { try { localStorage.setItem("map-key-open", keyEl.open ? "1" : "0"); } catch (e) {} });
  const box = document.getElementById("map-box"), svg = document.getElementById("map-svg");
  const gEdges = document.getElementById("map-edges"), gBands = document.getElementById("map-bands"), gBandsEst = document.getElementById("map-bands-est"), gCaps = document.getElementById("map-caps"), gNodes = document.getElementById("map-nodes"), gFigs = document.getElementById("map-figs"), gOver = document.getElementById("map-over");
  const endsEl = document.getElementById("map-ends");
  const emptyEl = document.getElementById("map-empty"), asideEl = document.getElementById("map-aside");

  // ---------- plain-words helpers (same wording rules as the page)
  const nice = (n) => String(n || "job").replace(/\.(py|sh|jl|R|m|js|ipynb)\b/g, "").replace(/[\s_-]+/g, " ").trim() || "job";
  const plabel = (p) => { const s = String(p || "").split(/[\\/]/).pop().replace(/[_-]+/g, " ").trim(); return s ? s[0].toUpperCase() + s.slice(1) : ""; };
  const mshort = window.mshort;
  const mnice = (m) => { const x = mshort(m).match(/^([a-z]+)-(\d+)-(\d+)/); return x ? `${x[1][0].toUpperCase()}${x[1].slice(1)} ${x[2]}.${x[3]}` : mshort(m); };
  const cap = (s) => s ? s[0].toUpperCase() + s.slice(1) : s;
  const norm = (s) => String(s || "").toLowerCase().replace(/[^a-z0-9]/g, "");
  const span = (s) => { const m = Math.round(s / 60); return m < 1 ? "<1 min" : m < 60 ? `${m} min` : `${Math.floor(m / 60)} h${m % 60 ? " " + (m % 60) + " min" : ""}`; };
  // a moment s seconds from now as a wall-clock time ("18:40", or "Sat 09:10" past today): a queued job's finish or start
  // reads as a time of day, which cannot be mistaken for a duration
  const clockAt = (s) => { const d = new Date(Date.now() + s * 1000), now = new Date();
    const hm = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hour12: false });
    return d.toDateString() === now.toDateString() ? hm : d.toLocaleDateString([], { weekday: "short" }) + " " + hm; };
  const spanC = (s) => { const m = Math.round(s / 60); return m < 1 ? "<1m" : m < 60 ? `${m}m` : `${Math.floor(m / 60)}h${m % 60 ? String(m % 60).padStart(2, "0") + "m" : ""}`; };   // compact, for narrow boxes
  const hash = (s) => { let h = 0; for (const c of String(s)) h = (h * 31 + c.charCodeAt(0)) >>> 0; return h; };
  const plural = (n, w) => `${n} ${w}${n === 1 ? "" : "s"}`;

  // Colours come from the page's shared model (window.wsColors in index.html): hue = project, shade = agent within it.
  const W = window.wsColors, GREY = W.GREY;
  const clean = (s) => String(s == null ? "" : s).trim().replace(/(?:[.]{2,}|…)+$/, "").trim();

  // "Waiting on <job>" for an agent blocked on jobs: its foreground waits, or a background command does while its turn is over
  const waitLabel = (a) => {
    const ids = a.waits_on && a.waits_on.length ? a.waits_on : a.waiting_job ? [a.waiting_job] : [];
    const js = (window.__lastStatus && window.__lastStatus.jobs) || [], j = js.find((x) => x.id === ids[0]);
    return j ? `Waiting on ${j.label || nice(j.name)}${ids.length > 1 ? ` +${ids.length - 1}` : ""}` : "Waiting on a job";
  };
  // A job's name on the Map (and in the Activity tab's calendar chart, window.mapJobNamer): its label, else, for sibling jobs
  // (one owner, one script) that all read "run source", the part of its `why` that differs from its siblings' ("shared neutron
  // source: replays of ..." -> "Replays"), cut at the first clause mark, then at the first linking word when that still tells
  // the siblings apart; else its plain script name.
  function jobNamer(jobs, agentOf) {
    const sibName = new Map(), grp = new Map();
    for (const j of jobs) if (!j.label && j.why) { const a = agentOf(j), k = `${a ? a.id : "p:" + j.project}|${norm(nice(j.name))}`; if (!grp.has(k)) grp.set(k, []); grp.get(k).push(j); }
    for (const js of grp.values()) {
      const ws = [...new Set(js.map((j) => String(j.why).trim()))];
      if (ws.length < 2) continue;
      const pre = ws.reduce((a, w) => { let i = 0; while (i < a.length && a[i] === w[i]) i++; return a.slice(0, i); });
      const cut = Math.max(...[":", ",", ";"].map((c) => pre.lastIndexOf(c)));   // the shared lead-in ends at a clause mark
      const core = (w) => w.slice(cut + 1).trim().split(/\s*[,;:(]\s*|\s+[-–—]\s+/)[0].trim();
      const head = (c) => c.split(/\s+(?:for|to|of|from|in|on|at|so|because|against|that|which|using|via)\s+/i)[0];
      const cores = [...new Set(ws.map(core))];
      if (cores.length < 2 || cores.some((c) => !c)) continue;
      const short = new Set(cores.map(head)).size === cores.length;
      for (const j of js) { const c = core(String(j.why).trim()); sibName.set(j.id, cap(short ? head(c) : c)); }
    }
    return (j) => j.label || sibName.get(j.id) || nice(j.name);
  }
  // The jobs the Map draws: live ones, plus failures from the last FAIL_KEEP_S.
  const mapJobs = (st) => (st.jobs || []).filter((j) => !j.node).filter((j) => LIVE.has(j.state) || (failKind(j) && st.t - (j.ended || 0) < FAIL_KEEP_S))
    .sort((x, y) => (x.submitted || 0) - (y.submitted || 0));
  // jobs not on the Map (held ones) are named among the Map's jobs plus themselves; the Map's own jobs keep the Map's names
  window.mapJobNamer = (st, extra) => {
    const base = mapJobs(st), ids = new Set(base.map((j) => j.id)), agentOf = (j) => W.agentOf(j), nb = jobNamer(base, agentOf);
    const more = (extra || []).filter((j) => !ids.has(j.id)), nx = more.length ? jobNamer(base.concat(more), agentOf) : nb;
    return (j) => ids.has(j.id) ? nb(j) : nx(j);
  };
  window.agState = (a) => agState(a);   // the chat's header says the same words (index.html)
  function agState(a) {
    const own = window.localState(a);   // what only a local session can be (index.html)
    if (own) return [own.cls, own.label];
    if (a.answered_tap) return ["working", "Answered"];
    if (a.needs_you || a.status === "waiting") return ["needs", "Needs you"];
    if (a.compacting) return ["working", "Compacting"];
    if (a.status === "busy" && !a.waiting_job && !(a.activity && a.activity.t >= a.status_t - 1) && !(a.subagents && a.subagents.active)) return ["working", "Thinking"];
    if (a.status === "busy") return ["working", a.waiting_job ? waitLabel(a) : "Working"];
    if (a.waits_on && a.waits_on.length) return ["working", waitLabel(a)];
    if (a.waiting_bg && a.status === "idle") return ["working", "Waiting"];   // a background wait whose job is not known
    if (a.status === "idle") return !a.turn_failed && (a.closed || a.status_since < FRESH_S) ? ["done", "Finished"] : ["idle", "Idle"];
    return ["working", "Working"];
  }


  // Agent state as a small animated figure (top-right of the agent box): asleep = idle, content = just finished,
  // at a laptop = working, glancing at an hourglass = waiting on a job, waving = needs you. 20 x 20, centred on 0,0.
  const FACE = (cx, cy, r) => `<circle class="fh" cx="${cx}" cy="${cy}" r="${r}"/>`;
  const FIGS = {
    idle: FACE(-2, 2.5, 6) + `<path d="M-5.4 2.4q1.2 1.1 2.4 0M-1 2.4q1.2 1.1 2.4 0M-3.4 5.6h2.4"/>`
      + `<text class="fz z1" data-tiny="drawing" x="4" y="-3">z</text><text class="fz z2" data-tiny="drawing" x="6.5" y="-6.5">z</text>`,
    done: FACE(0, 0.5, 7) + `<path d="M-4.2 -0.6q1.3 -1.6 2.6 0M1.6 -0.6q1.3 -1.6 2.6 0M-3 2.6q3 2.8 6 0"/>`,
    working: FACE(0, -3.2, 5.2) + `<g class="fe"><circle cx="-1.9" cy="-2.6" r="0.75"/><circle cx="1.9" cy="-2.6" r="0.75"/></g>`
      + `<rect x="-5.5" y="3.4" width="11" height="5" rx="0.8"/><path d="M-8 9.2h16"/>`
      + `<path class="ft t1" d="M-3.6 5.4h4"/><path class="ft t2" d="M-3.6 7h6"/>`,
    wait: FACE(-1.8, 0.6, 6.4) + `<g class="fg"><circle cx="-3.9" cy="-0.6" r="0.9"/><circle cx="0.3" cy="-0.6" r="0.9"/></g>`
      + `<path d="M-4.2 3.8h4.6"/><g class="fhg"><path d="M5 -9.4h4.4M5 -3.2h4.4M5.4 -9.4q0 2.2 1.8 3.1q-1.8 0.9 -1.8 3.1M9 -9.4q0 2.2 -1.8 3.1q1.8 0.9 1.8 3.1"/></g>`,
    compact: FACE(0, 0.5, 5.6) + `<path d="M-3.2 -1.4l1.6 1.2l-1.6 1.2M3.2 -1.4l-1.6 1.2l1.6 1.2M-1.6 3.4q0.8 -0.7 1.6 0q0.8 0.7 1.6 0"/>`
      + `<g class="fsl"><path d="M-9.6 -6v13M-8.2 -1.8l1.6 1.8l-1.6 1.8"/></g><g class="fsr"><path d="M9.6 -6v13M8.2 -1.8l-1.6 1.8l1.6 1.8"/></g>`,
    grave: `<path class="fh" d="M-5 7.6V-2.4q0 -5.6 5 -5.6q5 0 5 5.6V7.6Z"/><path d="M0 -5v6.4M-2.4 -2.6h4.8M-8.4 7.6h16.8"/>`
      + `<path class="fgr" d="M-7.4 7.6l-0.6 -1.8M-6.6 7.6l0.3 -2M6.2 7.6l-0.4 -1.9M7.2 7.6l0.5 -1.7"/>`,
    gravefail: `<path class="fh" d="M-5 7.6V-2.4q0 -5.6 5 -5.6q5 0 5 5.6V7.6Z"/><path d="M0 -5v6.4M-2.4 -2.6h4.8M-8.4 7.6h16.8M4.2 -5.4l-1.4 1.6l1.2 1.5l-1 1.6"/>`,
    failed: FACE(0, 0.5, 7) + `<path d="M-4.2 -2.6l2 2M-2.2 -2.6l-2 2M2.2 -2.6l2 2M4.2 -2.6l-2 2M-3 4.6q3 -2.6 6 0"/>`,
    term: `<rect class="fh" x="-8" y="-6.5" width="16" height="13" rx="2"/><path d="M-8 -3.2h16M-5.4 -0.6l2.2 2l-2.2 2"/><path class="fc" d="M0.4 3.6h3.6"/>`,
    termdone: `<rect class="fh" x="-8" y="-6.5" width="16" height="13" rx="2"/><path d="M-8 -3.2h16M-3.6 1.4l2.2 2.2l4.6 -4.6"/>`,
    needs: FACE(-2.2, 1.4, 6.2) + `<circle class="fd" cx="-4.2" cy="0.3" r="0.8"/><circle class="fd" cx="-0.2" cy="0.3" r="0.8"/><circle cx="-2.2" cy="4.2" r="1"/>`
      + `<g class="fw"><path d="M3.4 4.2L5.6 -1.4"/><path class="fp" d="M4.6 -1.2q-0.6 -2.4 0.4 -3.6M5 -4.8l-0.2 -2.6M6.3 -5.2v-3M7.6 -4.9l0.3 -2.6M8.4 -3.6l0.9 -1.6M4.8 -1.4q2.4 1 4.2 -0.4q0.6 -1.6 -0.6 -2.2"/>`
      + `<path class="fwm" d="M10.2 -8.6q1 1 1 2.4M10.6 -2.8q0.9 -0.7 1.2 -1.8"/></g>`,
  };
  const DISC = (k) => `<circle class="fdisc d-${k}" r="9"/>`;
  Object.assign(FIGS, {
    working: DISC("run") + `<path class="fhe" d="M-4.6 -1.4a1.7 1.7 0 0 0 3.4 0zM1.4 -1.4a1.7 1.7 0 0 0 3.4 0z"/>`
      + `<path class="fl" style="stroke-width:1.4" d="M-5 -4.4L-1.5 -3.1M5 -4.4L1.5 -3.1"/>`
      + `<path class="fl" style="stroke-width:1.4" d="M-2.4 3.4q1.8 0.6 3.8 0"/><path class="ftg" d="M-0.5 3.7q0.2 1.4 1.1 1.3q0.9 -0.1 0.7 -1.4z"/>`
      + `<g transform="translate(-6.4 8.6)"><g class="fpen"><g transform="rotate(-125)"><path class="fpw" d="M0 0L2.4 -1.4V1.4z"/>`
      + `<path class="fpl" d="M0 0L0.9 -0.5V0.5z"/><rect class="fpb" x="2.4" y="-1.4" width="5.6" height="2.8"/>`
      + `<rect class="fpe" x="8" y="-1.4" width="1.8" height="2.8" rx="0.5"/></g></g></g>`,
    wait: DISC("stop") + `<g class="fg fw2"><circle cx="-2.4" cy="-1.6" r="1.5"/><circle cx="4" cy="-1.6" r="1.5"/></g><path class="fl" d="M-2.6 3.8h5"/>`,
    compact: DISC("run") + `<path class="fl" d="M-5 -3.6l2.6 1.8l-2.6 1.8M5 -3.6l-2.6 1.8l2.6 1.8M-3 4q1.5 -1.4 3 0q1.5 1.4 3 0"/>`,
    needs: `<g class="fbob">` + DISC("queue") + `<g class="fw2"><circle cx="-3.2" cy="-2.2" r="1.6"/><circle cx="3.2" cy="-2.2" r="1.6"/></g><circle class="fl" cx="0" cy="3.6" r="1.8"/></g>`,
    done: DISC("ok") + `<path class="fl" d="M-5 -1q1.8 -2.4 3.6 0M1.4 -1q1.8 -2.4 3.6 0M-3.8 2.6q3.8 3.4 7.6 0"/>`,
    idle: DISC("idle") + `<path class="fl fmut" d="M-5 -0.6q1.8 1.6 3.6 0M1.4 -0.6q1.8 1.6 3.6 0M-2 4h4"/><text class="fz z1" data-tiny="drawing" x="6.5" y="-6">z</text>`,
    failed: DISC("bad") + `<path class="fl" d="M-5 -3.4l3 3M-2 -3.4l-3 3M2 -3.4l3 3M5 -3.4l-3 3M-3.6 5q3.6 -3 7.2 0"/>`,
  });
  const figOf = (cls, sub) => cls === "needs" ? "needs" : cls === "working" ? (/^Waiting/.test(sub || "") ? "wait" : /^Compacting/.test(sub || "") ? "compact" : "working") : cls === "done" ? "done" : "idle";
  const SPARK_RAYS = [[0, 10.4], [31, 7.6], [64, 9.8], [97, 7.9], [129, 10.6], [161, 7.7], [194, 9.4], [227, 8.1], [260, 10.2], [292, 7.5], [325, 9.6]];   // same geometry as the page's SPARK

  // ---------- 1. the graph: nodes (layer 0..4) and edges, from one status snapshot
  const OUT_HOLD_S = 120;
  let outSeen = -1e15;   // last time there was load outside the manager worth a box
  const held = new Map();   // session id -> its tile's group (build), kept when it ends
  function build(st, opt) {
    opt = opt || {};
    const T = st.t, m = st.machine || {};
    const nodes = [], edges = [], byKey = new Map();
    const add = (n) => { n.label = clean(n.label); n.out = []; n.in = []; n.frac = null; nodes.push(n); byKey.set(n.k, n); return n; };
    const link = (from, to, o) => { const e = Object.assign({ k: from.k + ">" + to.k, from, to, w: LINE_W, op: 0.5, color: from.color, flow: false, band: false }, o); edges.push(e); from.out.push(e); to.in.push(e); return e; };

    // Agents: everything except idle-for-over-a-day (the rule the agent cards use).
    // idle sessions (nothing to do, not just finished, not waiting on a job) are hidden; the "N idle" pill above the map
    // (index.html, via window.mapToggleIdle) shows them at the top of the agents
    const isOld = W.isOld;   // the same rule decides which agents have no colour
    const olderOpen = ui.open.has("ag:older");
    const agents = (st.agents || []).filter((a) => olderOpen || !isOld(a))
      .sort((x, y) => (x.started || 0) - (y.started || 0) || (x.id < y.id ? -1 : x.id > y.id ? 1 : 0));   // same second: by id, not by the status's order, which an ending changes
    // Jobs: live ones, plus failures from the last hour.
    const jobs = mapJobs(st);
    W.update(st);
    const agentOf = (j) => W.agentOf(j);
    const ajobs = new Map();
    for (const j of jobs) { const a = agentOf(j); if (a) { if (!ajobs.has(a.id)) ajobs.set(a.id, []); ajobs.get(a.id).push(j); } }

    // Which project each agent works on: its jobs' project, else the labelled one, else its folder.
    const projOfAgent = (a) => W.projectOf(a);
    const aproj = new Map(agents.map((a) => [a.id, projOfAgent(a)]));
    // a job whose agent has no card (hidden with the idle ones) hangs from its project, like a job with no agent
    const orphan = jobs.filter((j) => { const a = agentOf(j); return !a || !aproj.has(a.id); });
    const plabels = [...new Set([...aproj.values(), ...orphan.map((j) => W.nameOf(j.project) || "Unknown")])].sort((x, y) => x.localeCompare(y));
    const pidx = (lab) => plabels.indexOf(lab);
    const pnode = new Map();
    for (const lab of plabels) {
      const key = lab.toLowerCase();
      pnode.set(lab, add({ k: "p:" + key, layer: 0, shape: "ptag", label: lab, sub: "", color: W.project(lab), cls: "idle", nav: { t: "project", label: lab } }));
    }
    // Agents: sleeping ones float to the top (out of the way of the work below), then by project, so same-project
    // nodes sit together and positions stay put between polls.
    const anode = new Map(), shadeN = new Map();
    // A session keeps the group it was in when it ended (held): an ending moves no tile. One first seen ended, or whose last
    // turn failed, stands with the others that are not asleep.
    const groupOf = (a) => {
      if (isOld(a)) return 0;
      const g = a.closed ? held.get(a.id) || 2 : agState(a)[0] === "idle" && !a.turn_failed ? 1 : 2;
      held.set(a.id, g);
      return g;
    };
    const asleep = new Map(agents.map((a) => [a.id, groupOf(a)]));
    const ordered = [...agents].sort((x, y) => asleep.get(x.id) - asleep.get(y.id) || pidx(aproj.get(x.id)) - pidx(aproj.get(y.id)));
    for (const a of ordered) {
      const [cls, lab] = agState(a), pn = pnode.get(aproj.get(a.id));
      const si = shadeN.get(pn.k) || 0; shadeN.set(pn.k, si + 1);
      // 12+ auto-compactions: due to be replaced by a fresh session (global CLAUDE.md, "Staying replaceable")
      const ncmp = (a.compactions || []).length, cdue = ncmp >= 12 ? ` · ${ncmp} compactions` : "";
      const full = lab + (a.model ? " · " + cap(mnice(a.model)) : "") + cdue;
      const n = add({ k: "a:" + a.id, layer: 1, shape: "agent", label: a.name, sub: opt.phone ? (cdue ? `Replace (${ncmp})` : lab.replace(/^Waiting on .*/, "Waiting")) : full, tip: opt.phone ? full : undefined, color: W.agent(a), cls, extra: cdue ? "cmpdue" : "", nav: { t: "agent", id: a.id }, open: a.open_url || null, chat: window.canChat && a.entrypoint === "local-agent" ? a.id : null, fig: figOf(cls, lab) });
      anode.set(a.id, n);
      link(pn, n, { color: n.color, op: cls === "working" || cls === "needs" ? 0.6 : 0.12, flow: cls === "working" });   // the line is the agent's
    }
    // an agent's task title that names a job by ID ("Waiting on job 1127-211913-b5f3") shows the job's name instead
    const jobRefs = (s) => String(s || "").replace(/(?:\bjobs?\s+)?\b(\d{4}-\d{6}-[0-9a-f]{4})\b/g, (m, id) => {
      const j = (st.jobs || []).find((x) => x.id === id); return j ? `“${j.label || nice(j.name)}”` : "a job"; });
    // Helpers: subagents and background commands while they run; once ended they leave the card.
    for (const a of ordered) {
      const an = anode.get(a.id);
      // a running background command that only waits for jobs shown on this map is drawn as a stick figure on that job instead
      const onMap = (id) => jobs.some((j) => j.id === id && LIVE.has(j.state));
      const hs = (a.helpers || []).filter((h) => !(h.kind === "shell" && h.state === "running" && h.waits && h.waits.length && h.waits.every(onMap)))
        .filter((h) => h.state === "running").sort((x, y) => (x.started || 0) - (y.started || 0));
      const shown = hs.slice(0, 4);
      // they live inside the session's box: one row each (figure + title), running ones first, then "+N more"
      an.hrows = shown.map((h) => {
        const run = h.state === "running", fail = h.state === "failed", shell = h.kind === "shell";
        return { t: jobRefs(h.title) || (shell ? "Background task" : "Subagent"), cls: run ? "run" : fail ? "fail" : "fin",
          fig: run ? (shell ? "term" : "working") : fail ? "gravefail" : "grave",
          tip: (shell ? "Background task" : "Subagent") + (h.model ? " · " + cap(mnice(h.model)) : "") + (run ? " · running" : fail ? " · failed" : " · done") };
      });
      if (hs.length > shown.length) an.hrows.push({ t: `+${hs.length - shown.length} more`, cls: "fin", fig: null, tip: "Open the agent" });
      if (an.hrows.length) an.tip = (an.sub || "") + " · " + an.hrows.map((r) => r.t + " (" + r.tip + ")").join("; ");
    }
    // Machine numbers first: they decide whether "Everything else" needs a slot in the Running row.
    const ncpu = m.ncpu || 24, memTotal = m.mem_total || 1;
    const busyThr = Math.min(ncpu, (m.cpu_busy || 0) / 100 * ncpu);
    const usedMem = Math.max(0, (m.mem_total || 0) - (m.mem_avail || 0));
    const gpu = m.gpu && m.gpu.util != null ? m.gpu : null;
    const unm = (st.unmanaged || []).reduce((s, u) => s + (u.cpu_now || 0), 0) / 100;
    const runJ = jobs.filter((j) => j.state === "running");
    // a paused job is frozen but keeps its memory: its memory is a job's, not "Everything else"
    const sumCpu = runJ.reduce((s, j) => s + (j.cpu_now || 0) / 100, 0), sumMem = jobs.filter((j) => j.state === "running" || j.state === "paused").reduce((s, j) => s + (j.mem_now || 0), 0);
    const nGpu = runJ.filter((j) => j.gpu).length;
    const outCpu = Math.max(0, busyThr - sumCpu), outMem = Math.max(0, usedMem - sumMem);
    const outGpu = !!gpu && !nGpu && gpu.util >= 5;
    // "Everything else" takes a slot in the running row, which reshuffles the jobs and the queue stacked on them: load hovering
    // at the threshold must not flip it every poll, so it shows at once and leaves only after OUT_HOLD_S below the threshold
    if (outCpu >= 0.5 || unm >= 0.5 || outMem >= GB || outGpu) outSeen = Date.now();
    // phone: the running row has opt.slots slots (as many boxes as fit at JOB_MIN_W, at least the 3 gauge columns) and
    // "Everything else" only gets a free one: it never squeezes the jobs below that (the gauges still show the outside load)
    const slots = opt.slots || 3;
    const jn = jobNamer(jobs, agentOf);
    const ends = [];   // when each job should finish, for the next-hour strip under the gauges: { id, label, color, t seconds from now }
    const plOf = (j) => { const a = agentOf(j); return a && aproj.has(a.id) ? aproj.get(a.id) : (W.nameOf(j.project) || "Unknown"); };
    const srcOf = (j) => { const a = agentOf(j); return (a && anode.get(a.id)) || pnode.get(plOf(j)); };   // an owner hidden with the idle ones has no card: the job hangs from its project
    const colorOf = (j) => srcOf(j).color;
    // phone: an agent's running jobs of the same name (GPU or not alike) share one column of the running row
    const colKey = (j) => { const a = agentOf(j); return `${a ? a.id : "p:" + plOf(j)}|${norm(jn(j))}|${j.gpu ? 1 : 0}`; };
    const hasOut = Date.now() - outSeen < OUT_HOLD_S * 1000 && (!opt.phone || new Set(runJ.map(colKey)).size < slots);
    const qkey = (j) => j.queued_at != null ? j.queued_at : (j.submitted || 0);
    const ord = (x, y) => qkey(x) - qkey(y) || (x.submitted || 0) - (y.submitted || 0);
    // Time estimates: a running job's time left comes from its progress lines, else from its --eta minus the time so far;
    // a queued job's from what runs before it plus its own --eta.
    const etaS = (s) => { let t = 0, ok = false; String(s || "").replace(/(\d+(?:\.\d+)?)\s*(d|h|m|s)/gi, (m, v, u) => { ok = true; t += parseFloat(v) * { d: 86400, h: 3600, m: 60, s: 1 }[u.toLowerCase()]; }); return ok ? t : null; };
    const leftOf = (j) => { if (j.progress && j.progress.left != null) return j.progress.left; const e = etaS(j.eta); return e != null && j.elapsed != null ? Math.max(0, e - j.elapsed) : null; };

    // RUNNING: the only jobs that touch the machine; every job is its own box. On a phone they share one row above the gauges
    // (narrowing to fit), where jobs of one colKey stand on each other.
    const rg = runJ.map((j) => ({ k: "j:" + j.id, js: [j], pl: plOf(j) }));
    rg.sort((x, y) => {
      const ax = agentOf(x.js[0]) ? ordered.indexOf(agentOf(x.js[0])) : 1e6, ay = agentOf(y.js[0]) ? ordered.indexOf(agentOf(y.js[0])) : 1e6;
      return pidx(x.pl) - pidx(y.pl) || ax - ay || (x.js[0].submitted || 0) - (y.js[0].submitted || 0);
    });
    for (const e of window.clusterEnds ? window.clusterEnds(st) : []) ends.push(e);   // cluster jobs' finish times join the strip (drawn in the cluster block at the end of this file)
    const gnodes = [];
    for (const g of rg) {
      const j = g.js[0], cpu = j.cpu_now || 0;
      let node;
      {
        const thr = Math.max(1, Math.round(cpu / 100));
        // time left first: on a narrow box it is what survives the cut
        // over its estimate: how long it has run against what it was meant to take ("1h44m/1h": ran 1h44m of an estimated 1h)
        const lf = leftOf(j), est = etaS(j.eta), over = j.elapsed != null ? spanC(j.elapsed) + (est ? `/${spanC(est)}` : " so far") + " · " : "";
        const left = lf == null ? "" : lf <= 0 ? over : "~" + spanC(lf) + " left · ";
        const sub = left + (cpu >= 50 || !j.gpu ? plural(thr, "thread") : "GPU") + (j.gpu && cpu >= 50 ? " + GPU" : "");
        // subS: the state line for a narrow box, the time alone (or the threads when there is no time)
        const subS = lf == null ? plural(thr, "thread") : lf <= 0 ? over.replace(/ · $/, "").replace(" so far", "") : "~" + spanC(lf);
        for (const x of g.js) { const l = leftOf(x); if (l != null) ends.push({ id: x.id, label: jn(x), color: colorOf(x), t: Math.max(0, l) }); }
        node = add({ k: g.k, layer: 3, shape: "job", label: jn(j), sub, subS, color: colorOf(j), cls: "working", nav: { t: "job", id: j.id }, job: g, ck: colKey(j) });
        if (j.progress && j.progress.frac != null) node.frac = Math.max(0, Math.min(1, j.progress.frac));
        link(srcOf(j), node, { op: 0.6, flow: true });
      }
      gnodes.push(node);
    }

    // WAITING: queue chains. Order = how the queue runs: a job comes after the unfinished job it waits for (`after`); independent
    // chains are separate sequences, ordered by queued_at then submission.
    const WS = new Set(["waiting", "queued", "paused", "starting"]);
    const WJ = jobs.filter((j) => WS.has(j.state)).sort(ord);
    const byId = new Map((st.jobs || []).map((j) => [j.id, j]));
    const inW = new Set(WJ.map((j) => j.id));
    const unmet = (j) => (j.after || []).map((id) => byId.get(id)).filter((p) => p && LIVE.has(p.state));
    const kids = new Map(), roots = [];
    for (const j of WJ) {
      const par = unmet(j).filter((p) => inW.has(p.id)).sort(ord).pop();
      if (par) { if (!kids.has(par.id)) kids.set(par.id, []); kids.get(par.id).push(j); } else roots.push(j);
    }
    const waitText = (j) => { const un = unmet(j), hp = (j.after || []).map((id) => byId.get(id)).find((p) => p && p.state === "held");
      return un.length ? "after " + jn(un[0]) + (un[0].state === "link-lost" ? " (link lost)" : "") + (un.length > 1 ? ` +${un.length - 1}` : "") : hp ? `after ${jn(hp)} (held)` : j.gpu ? "waiting for the GPU" : "waiting for threads"; };
    const seenW = new Set(), chains = [];
    const walk = (head, text) => {
      if (seenW.has(head.id)) return;
      const seq = [], pending = [];
      let cur = head;
      while (cur && !seenW.has(cur.id)) {
        seenW.add(cur.id); seq.push(cur);
        const ks = (kids.get(cur.id) || []).filter((k) => !seenW.has(k.id));
        for (const k of ks.slice(1)) pending.push([k, "after " + jn(cur)]);   // a branch starts its own sequence
        cur = ks[0];
      }
      chains.push({ head, seq, text });
      for (const [h, t] of pending) walk(h, t);
    };
    // jobs that wait for nothing but a free GPU / free threads run in queue order: one sequence per resource, after the dependent chains
    const plain = roots.filter((j) => !unmet(j).length && !(kids.get(j.id) || []).length);
    for (const r of roots) if (!plain.includes(r)) walk(r, waitText(r));
    for (const gp of [true, false]) {
      const seq = plain.filter((j) => !!j.gpu === gp);
      if (seq.length) { for (const j of seq) seenW.add(j.id); chains.push({ head: seq[0], seq, text: waitText(seq[0]), plain: true }); }
    }
    for (const j of WJ) walk(j, waitText(j));   // anything left over (a dependency cycle)
    // A queue whose next job starts when a running job ends (it waits `after` that job, or it is the GPU queue behind the job
    // holding the GPU) is stacked right on top of that job, next-to-run nearest it: when the job ends, the next one drops in.
    const runKey = new Map(rg.map((g) => [g.js[0].id, g.k]));
    const runByKey = new Map(rg.map((g) => [g.k, g.js[0]]));
    const gpuRun = runJ.find((j) => j.gpu && runKey.has(j.id));
    const chipAnc = new Map(), finAt = new Map();   // queued job id -> its stack's anchor / when it should end
    const anchorOf = (c) => {
      const un = unmet(c.head);
      if (un.length) { if (!un.every((p) => runKey.has(p.id) || chipAnc.has(p.id))) return null; const p = un.sort(ord).pop(); return runKey.get(p.id) || chipAnc.get(p.id); }
      return c.head.gpu && c.head.state === "queued" && gpuRun ? runKey.get(gpuRun.id) : null;
    };
    const chipOf = new Map();   // queued job id -> key of the stack that shows it
    // Each running job carries ONE stack of the jobs waiting behind it (directly or through a chain of waiting jobs): "5 waiting",
    // one pip per job grouped by stage, when the first one starts; a tap opens it in place as an ordered list. A queue that
    // hangs from no running job (it waits for threads, the GPU or a held job) is a stack of its own, saying what it waits for.
    // Chains that wait only for the GPU are one line behind the job holding the GPU: timed end to end, in the server's GPU
    // queue order (a chain whose head has dependants is walked as its own chain above, so the line can come in pieces).
    const gq = st.gpu_queue || [];
    const resQ = (c) => !unmet(c.head).length && c.head.gpu && c.head.state === "queued" && !!gpuRun;
    const gqi = (c) => { const i = gq.indexOf(c.head.id); return i < 0 ? 1e9 : i; };
    chains.sort((a, b) => (resQ(a) ? 1 : 0) - (resQ(b) ? 1 : 0) || (resQ(a) ? gqi(a) - gqi(b) : 0));
    const resN = new Map(), resT = new Map(), resPrev = new Map();   // anchor key -> GPU-line jobs so far / seconds until the line's last one ends / that last job
    // A GPU job that waits on another job joins the back of the GPU line only once that job is done (first come, first served
    // from then), so it starts no sooner than the line now queued is through: gpuFree, pushed on by each such job as it is timed.
    let gpuFree = gpuRun ? leftOf(runByKey.get(runKey.get(gpuRun.id))) : 0;
    for (const c of chains) if (resQ(c)) for (const j of c.seq) { const d = etaS(j.eta); gpuFree = gpuFree != null && d != null ? gpuFree + d : null; }
    const stk = new Map(), stackOf = new Map(), depth = new Map();   // stack key -> its jobs; queued job id -> its stack / its stage (1 = next)
    for (const c of chains) {
      const anc = anchorOf(c), res = !!anc && resQ(c), n0 = res ? resN.get(anc) || 0 : 0;
      const par = unmet(c.head).sort(ord).pop(), parQ = par && depth.has(par.id) ? par : null;   // a branch off a queued job
      const k = anc ? "q:" + anc : parQ ? stackOf.get(parQ.id) : "q:" + c.head.id;
      if (!stk.has(k)) stk.set(k, { anc, text: c.text, rows: [] });
      let t = parQ ? (finAt.has(parQ.id) ? finAt.get(parQ.id) : null) : anc ? (res && n0 ? resT.get(anc) : leftOf(runByKey.get(anc))) : null;   // seconds until this job starts, while known
      c.seq.forEach((j, i) => {
        if (j.gpu && !res && t != null) t = gpuFree != null ? Math.max(t, gpuFree) : null;
        const d = etaS(j.eta), fin = t != null && d != null ? t + d : null;
        if (j.gpu && !res) gpuFree = fin;
        const p = c.plain ? null : i > 0 ? c.seq[i - 1] : parQ, un = unmet(j).sort(ord);   // p: the queued job this one waits for
        const pid = res ? (i > 0 ? c.seq[i - 1].id : n0 ? resPrev.get(anc) : gpuRun.id) : p ? p.id : un.length ? un[un.length - 1].id : null;
        depth.set(j.id, res ? n0 + i + 1 : p ? depth.get(p.id) + 1 : 1);
        stk.get(k).rows.push({ j, dep: depth.get(j.id), t, fin, d, pid, gpu: res, base: waitText(j) });
        stackOf.set(j.id, k);
        if (anc) chipAnc.set(j.id, anc);
        if (fin != null) { finAt.set(j.id, fin); ends.push({ id: j.id, label: jn(j), color: colorOf(j), t: fin }); }
        t = fin;
      });
      if (res) { resN.set(anc, n0 + c.seq.length); resT.set(anc, t); resPrev.set(anc, c.seq[c.seq.length - 1].id); }
    }
    const lcf = (x) => /^[A-Z][a-z]/.test(x) ? x[0].toLowerCase() + x.slice(1) : x;   // a name inside a sentence
    const whenOf = (t) => t < 60 ? "starts next" : `starts ~${clockAt(t)}`;
    for (const [k, s] of stk) {
      const rows = s.rows.sort((a, b) => a.dep - b.dep || (a.t == null ? 1e12 : a.t) - (b.t == null ? 1e12 : b.t) || ord(a.j, b.j));
      // jobs of one name in a stack are told apart by their place: "Replays (1 of 3)"
      const cnt = new Map(), no = new Map(), name = new Map();
      for (const r of rows) cnt.set(jn(r.j), (cnt.get(jn(r.j)) || 0) + 1);
      for (const r of rows) { const l = jn(r.j), n = cnt.get(l); no.set(l, (no.get(l) || 0) + 1); name.set(r.j.id, n > 1 ? `${l} (${no.get(l)} of ${n})` : l); }
      const nm = (id) => lcf(name.get(id) || (byId.has(id) ? jn(byId.get(id)) : "another job"));
      const stages = [];
      for (const r of rows) stages[r.dep - 1] = (stages[r.dep - 1] || 0) + 1;
      const ts = rows.map((r) => r.t).filter((x) => x != null), t0 = ts.length ? Math.min(...ts) : null;
      const items = rows.map((r) => {
        const when = r.fin != null ? `done ~${clockAt(r.fin)}` : r.t != null ? whenOf(r.t) : r.d != null ? `runs ~${spanC(r.d)}` : "";
        const wait = r.pid ? `after ${nm(r.pid)}${r.gpu ? " on the GPU" : ""}` : r.base;
        return { id: r.j.id, name: name.get(r.j.id), wait: [r.j.state === "paused" ? "paused" : "", wait, when].filter(Boolean).join(" · ") };
      });
      const head = rows[0].j, open = ui.open.has(k), all = ui.open.has(k + "|all");
      add({ k, layer: 3, shape: "chip", label: `${rows.length} waiting`, sub: t0 != null ? whenOf(t0) : s.anc ? "" : s.text,
        stk: { k, pips: stages.filter(Boolean), open, all, items: open ? items : [] },
        tip: items.map((x, i) => `${i + 1}. ${x.name}: ${x.wait}`).join("; ") + ` · ${plOf(head)}`, color: colorOf(head),
        cls: rows.every((r) => r.j.state === "paused") ? "paused" : "wait", nav: { t: "expand", id: k }, cg: k, chev: false, anc: s.anc || undefined, si: 0 });
      for (const r of rows) chipOf.set(r.j.id, k);
    }
    // recently failed: small red chips, one per job, no order. A failure the agent has since re-run (a later
    // job of the same name from the same agent that did not fail: done, running or queued) is dealt with: no chip.
    const fkey = (j) => { const a = agentOf(j); return `f:${a ? a.id : "-"}:${norm(nice(j.name))}`; };
    const retried = new Map();   // key -> latest submit time of a run that did not fail
    for (const j of st.jobs || []) if (!failKind(j)) { const k = fkey(j); retried.set(k, Math.max(retried.get(k) || 0, j.submitted || 0)); }
    for (const j of jobs) if (failKind(j) && (retried.get(fkey(j)) || 0) <= (j.submitted || 0)) {
      const kind = failKind(j), chk = kind === "check", set = kind === "setup";   // a check's no is neutral; a broken setup is amber
      // a no and a broken setup say so in words; only a fault keeps the red X
      const said = chk ? window.expectWords(j) || "check said no" : set ? "setup broken" : "";
      add({ k: "f:" + j.id, layer: 3, shape: "chip", label: jn(j), sub: said, tip: `${said ? said[0].toUpperCase() + said.slice(1) : "Failed"} · ${plOf(j)}${j.reason ? " · " + j.reason : ""}`, color: colorOf(j), cls: chk ? "checkno" : set ? "setup" : "failed", nav: { t: "failed", id: j.id }, cg: "f", chev: false });
    }

    // Stick figures: an agent waiting for a job sits on that job's box (running box or queued chip).
    const boxOf = new Map();
    rg.forEach((g, i) => boxOf.set(g.js[0].id, gnodes[i]));
    for (const [id, k] of chipOf) { const c = byKey.get(k); if (c) boxOf.set(id, c); }
    for (const a of ordered) {
      const an = anode.get(a.id);
      for (const id of a.waits_on || []) {
        const bn = boxOf.get(id), j = byId.get(id);
        if (!bn || !j) continue;
        bn.sit = bn.sit || [];
        const ex = bn.sit.find((s) => s.id === a.id);
        if (ex) ex.job += " and " + jn(j); else bn.sit.push({ id: a.id, name: a.name, color: an.color, job: jn(j) });
      }
    }

    // Machine: CPU, memory, GPU as gauges; each incoming band ends in its own segment.
    const mc = add({ k: "m:cpu", layer: 4, shape: "gauge", icon: "CPU", label: "CPU", sub: `${Math.round(busyThr)}/${ncpu} threads`, color: "var(--accent)", cls: "mach", nav: { t: "machine", key: "cpu" } });
    const mm = add({ k: "m:mem", layer: 4, shape: "gauge", icon: "Memory", label: "Memory", sub: `${(usedMem / GB).toFixed(1)}/${(memTotal / GB).toFixed(0)} GB`, color: "var(--accent)", cls: "mach", nav: { t: "machine", key: "mem" } });
    const mg = gpu ? add({ k: "m:gpu", layer: 4, shape: "gauge", icon: "GPU", label: "GPU", sub: `${Math.round(gpu.util)}% · ${((gpu.mem_used || 0) / GB).toFixed(1)} GB`, color: "var(--accent)", cls: "mach", nav: { t: "machine", key: "gpu" } }) : null;
    for (const n of gnodes) {
      const js = n.job.js;
      const fc = Math.min(1, js.reduce((s, j) => s + (j.cpu_now || 0), 0) / 100 / ncpu), fm = Math.min(1, js.reduce((s, j) => s + (j.mem_now || 0), 0) / memTotal);
      const ng = js.filter((j) => j.gpu).length;
      if (fc > 0.004) link(n, mc, { band: true, frac: fc, op: 0.5, color: n.color });
      if (fm > 0.004) link(n, mm, { band: true, frac: fm, op: 0.5, color: n.color });
      // we do not measure the GPU per job: equal share per GPU job, drawn as an estimate
      // the GPU reading is real; only its split between several GPU jobs is a guess (equal shares, striped)
      if (mg && ng && nGpu) link(n, mg, { band: true, frac: Math.max(gpu.util / 100, 0.12) / nGpu * ng, op: nGpu > 1 ? 0.3 : 0.5, color: n.color, est: nGpu > 1 });
    }
    if (hasOut) {
      const o = add({ k: "j:outside", layer: 3, shape: "job", extra: "outside", label: "Everything else", sub: [outCpu >= 0.5 ? plural(Math.round(outCpu), "thread") : "", outMem >= GB ? `${(outMem / GB).toFixed(1)} GB memory` : "", outGpu ? "the GPU" : ""].filter(Boolean).join(" · ") || "a little load", color: GREY, cls: "idle", nav: { t: "outside" } });
      const hb = { band: true, op: 0.55, color: GREY, stroke: "url(#map-hatch)", hatch: true };
      if (outCpu >= 0.5) link(o, mc, Object.assign({ frac: Math.min(1, outCpu / ncpu) }, hb));
      if (outMem >= GB * 0.3) link(o, mm, Object.assign({ frac: Math.min(1, outMem / memTotal) }, hb));
      if (outGpu) link(o, mg, Object.assign({ frac: Math.min(1, gpu.util / 100) }, hb));
    }
    return { nodes, edges, ends, busy: { agents: agents.filter((a) => agState(a)[0] === "needs" || agState(a)[0] === "working").length, jobs: runJ.length } };
  }

  // ---------- text fitting: measured widths (canvas), wrap the name to two lines, ellipsis only after that
  const mctx = document.createElement("canvas").getContext("2d");
  let FAM = "sans-serif";
  const wcache = new Map();
  const tw = (s, px, wt) => {
    const k = wt + px + FAM + "|" + s;
    let v = wcache.get(k);
    if (v == null) {
      try { mctx.font = `${wt} ${px}px ${FAM}`; v = mctx.measureText(s).width * 1.03; } catch (e) { v = 0; }
      if (!v) v = s.length * px * 0.56;
      wcache.set(k, v);
    }
    return v;
  };
  const ell = (s, px, wt, maxW) => {
    s = String(s);
    if (tw(s, px, wt) <= maxW) return s;
    while (s.length > 1 && tw(s + "…", px, wt) > maxW) s = s.slice(0, -1);
    return s.trimEnd() + "…";
  };
  // cut at the end of a whole word, so a name never ends in a word cut short; null when not even the first word fits beside "…"
  const ellw = (s, px, wt, maxW) => {
    s = String(s);
    if (tw(s, px, wt) <= maxW) return s;
    for (let i = s.lastIndexOf(" "); i > 0; i = s.lastIndexOf(" ", i - 1)) { const h = s.slice(0, i).replace(/[\s,;:·(-]+$/, ""); if (h && tw(h + "…", px, wt) <= maxW) return h + "…"; }
    return null;
  };
  const BRK = " _-/·";
  function wrap(s, px, wt, maxW, maxLines, words) {
    const all = String(s).trim();
    s = all;
    const out = [], at = [];   // each line's start in `all`
    while (s && out.length < maxLines) {
      if (tw(s, px, wt) <= maxW) { out.push(s); break; }
      if (out.length === maxLines - 1) {
        let t = s, e = words ? ellw(t, px, wt, maxW) : ell(t, px, wt, maxW);
        // words: no whole word of the last line fits beside "…", so the line before ends the name ("Direct…", not "Direct" + "comparis…")
        if (e == null && out.length) { out.pop(); t = all.slice(at.pop()); e = ellw(t, px, wt, maxW); }
        out.push(e == null ? ell(t, px, wt, maxW) : e);   // a cut inside a word only when the first word alone is wider than the box
        break;
      }
      at.push(all.length - s.length);
      let k = 1;
      while (k < s.length && tw(s.slice(0, k + 1), px, wt) <= maxW) k++;
      let b = 0;
      for (let i = k; i > 0; i--) if (s[i] === " " || BRK.includes(s[i - 1])) { b = i; break; }
      if (b < 2) b = k;   // split inside a word only when the first word alone is wider than the box
      out.push(s.slice(0, b).trimEnd());
      s = s.slice(b).trimStart();
    }
    return out.length ? out : [""];
  }
  const rnd = (v) => Math.round(v * 10) / 10;
  const PANW = 420, PAN_N = 8, PROW = 44, PPAD = 6, PNOTCH = 7;   // open stack list: widest panel, rows shown before "N more", row height, padding, notch

  // ---------- 2. layout: horizontal columns on wide screens, top-to-bottom layers on phones
  // Spacing scale 4 / 8 / 16 / 24: 8 between nodes of one layer, 24 (+ a 20 px caption) between layers, 16 around the box and inside nodes.
  const wideGap = new Map();   // wide width -> the largest gap in front of the machine column used so far
  function layout(g, W, extra) {
    extra = extra || 0;   // phone: extra height above the gauges, grown until every thick band fits its S-curve without touching a box
    const vertical = W < 720;
    const layers = [0, 1, 2, 3, 4].filter((i) => g.nodes.some((n) => n.layer === i));
    const NH = vertical ? 40 : 48, SH = vertical ? 36 : 40, TH = 32, GH = vertical ? 64 : 120;
    const CAP = vertical ? 16 : 20, ROWGAP = 8, GAPL = vertical ? 12 : 24, EDGEGAP = 2, HX = 16, PADX = 16, AGX = 22;
    // (HR, HB0: session box row sizes, defined at the top)
    for (const n of g.nodes) n.hb = n.hrows && n.hrows.length ? HB0 + n.hrows.length * HR : 0;
    const hOf = (n) => n.shape === "ptag" ? TH : n.shape === "sub" || n.shape === "shell" ? SH : n.shape === "gauge" ? GH : NH + (n.frac != null ? 6 : 0);   // +6: room for the 4px progress bar under the text
    const gapX = W < 1100 ? 32 : 48;
    // wide: the gap in front of the machine column grows by `extra` until every thick band's S-curve fits inside it
    const nL = layers.length, colW = (W - (nL - 1) * gapX - (vertical ? 0 : extra)) / nL;
    const colX = (ci) => ci * (colW + gapX) + (ci === nL - 1 ? extra : 0);
    const gc = g.nodes.filter((n) => n.shape === "gauge").length || 3;
    const mw = (W - (gc - 1) * ROWGAP) / gc;
    const L = vertical ? mw : GH, usable = L - 2 * BAR0;
    for (const e of g.edges) {
      e.w = e.band ? Math.max(2, e.frac * usable) : LINE_W;
      // sw: the band's segment on its gauge (the true share). Every band is drawn at 40% of that width: a busy CPU or GPU
      // would otherwise send a band as wide as the gauge across the map. The gauge segments stay true.
      e.sw = e.w;
      if (e.band) e.w = Math.max(2, e.sw * 0.4);
    }
    // bands must fit their gauge's bar
    for (const n of g.nodes) if (n.shape === "gauge") {
      const bs = n.in.filter((e) => e.band), tot = bs.reduce((s, e) => s + e.w, 0);
      if (tot > usable) for (const e of bs) e.w *= usable / tot;
    }
    const sum = (es) => es.reduce((s, e) => s + e.w, 0) + Math.max(0, es.length - 1) * EDGEGAP;
    for (const n of g.nodes) {
      n.vertical = vertical;
      n.txx = n.shape === "gauge" ? (vertical ? BAR0 : BAR0 + BAR + 8) : PADX;
    }
    // fit the texts into the node's width: name wraps to two lines, state line stays one
    const fitNode = (n) => {
      n.hx = 0;
      // a narrow job box (phone, more jobs than gauges) gives its text more of its width
      const narrow = n.shape === "job" && vertical && n.w < 110;
      if (n.shape === "job") n.txx = narrow ? 11 : PADX;
      // an agent with a desk scene: its name uses the card's width (beside the Claude mark); the scene sits on the bottom row,
      // right of the one-word state, which is made tall enough for it (AGX)
      const scene = n.shape === "agent" && !!n.fig;
      const res = n.shape === "gauge" ? 0 : n.open || n.chat || n.fig ? OPEN_W : (n.cls === "failed" || n.cls === "paused" ? 16 : 0);
      const aw0 = Math.max(24, n.w - n.txx - (n.shape === "ptag" ? 4 : narrow ? 7 : PADX) - res - (n.shape === "gauge" && !vertical ? ICON_W : 0));   // phone: the icon sits above the state line, beside the short name
      const aw = scene ? Math.max(24, aw0 - (vertical ? PH_FIGCOL : FIGCOL)) : aw0;
      // phone: the desk scene is small, so the card stays short
      n.lines = n.shape === "gauge" ? [ell(n.label, FS1, 600, aw0)] : wrap(n.label, FS1, 600, aw0, 2, n.shape === "job");
      if (scene && vertical && n.lines[1] && tw(n.lines[1], FS1, 600) > aw) n.lines[1] = ell(n.label.slice(n.label.indexOf(n.lines[0]) + n.lines[0].length).trim(), FS1, 600, aw);   // phone: line 1 passes over the small scene's top, line 2 stops short of it
      // state line: drop middle facts (the model) before cutting any word short; a box too narrow for it shows its short form
      const sub = n.subS && tw(String(n.sub || ""), FS2, 400) > aw ? n.subS : n.sub;
      const parts = String(sub || "").split(" · ");
      while (parts.length > (n.shape === "agent" ? 1 : 2) && tw(parts.join(" · "), FS2, 400) > aw) parts.splice(1, 1);   // an agent: the state word outlasts all
      n.t2s = ell(parts.join(" · "), FS2, 400, aw);
      if (n.lines.length > 1) n.hx = HX;
      if (scene) {
        // the desk scene fills the bottom ~41 px of the card's right side: the card grows only when a name line long enough
        // to reach over the scene would sit that low (line i ends ~22 + 16 i px from the top)
        let k = -1; n.lines.forEach((l, i) => { if (tw(l, FS1, 600) > aw) k = i; });
        const need = vertical ? (k < 0 ? 35 : 51 + 16 * k) : (k < 0 ? 46 : 63 + 16 * k), base = NH + n.hx;   // phone: figure 0.7 x as tall
        n.hx += Math.max(0, need - base);
      }
      if (n.hrows) for (const r of n.hrows) r.s = ell(r.t, FS2, r.cls === "run" ? 600 : 400, Math.max(24, n.w - n.txx - 22 - 10));
    };
    let H;
    const caps = [];
    const flow = g.nodes.filter((n) => n.shape !== "chip"), chips = g.nodes.filter((n) => n.shape === "chip");
    // Waiting chips: small boxes in reading order. Consecutive chips of one queue chain are joined by a chevron in the gap
    // (a right chevron beside the next chip, or a down chevron above it when the chain wraps to a new row); chains start on their own row.
    const CPAD = 12, CG = 20, CRG = 34;   // CRG: room between chip rows for the stick figures sitting on the lower row
    const TAB = 6, PS = 6, PGAP = 5;   // a stack sits on its job's top edge, inset TAB each side; pip step; extra gap between stages
    const sizeStack = (n, maxW) => {   // header "5 waiting" + pips (beside it when they fit, else in rows under the text); open: its list
      const pad = maxW < 110 ? 9 : CPAD, aw = Math.max(24, maxW - pad * 2), s = n.stk;
      n.txx = pad; n.hx = 0; n.hxR = 0; n.w = maxW;
      // a narrow stack keeps its count whole: "5" for "5 waiting", "~16:25" for "starts ~16:25"
      n.lines = [tw(n.label, FS2, 600) <= aw ? n.label : ell(n.label.replace(/ waiting$/, ""), FS2, 600, aw)];
      const sub = n.sub && tw(n.sub, FS2, 400) > aw ? n.sub.replace(/^starts (~)?/, "$1") : n.sub;
      n.t2s = sub ? ell(sub, FS2, 400, aw) : "";
      const lw = Math.ceil(tw(n.lines[0], FS2, 600)), pw = s.pips.reduce((a, c) => a + c * PS, 0) + (s.pips.length - 1) * PGAP;
      const beside = lw + 8 + pw <= aw;
      let y = n.sub ? 40 : 28, x = beside ? pad + lw + 8 : pad, py = beside ? 11 : y - 2;
      s.pipXY = [];
      s.pips.forEach((c, si) => {
        if (si) x += PGAP;
        for (let i = 0; i < c; i++) { if (x + 4 > pad + aw) { x = pad; py += 8; } s.pipXY.push([rnd(x + 2), py]); x += PS; }
      });
      if (!beside) y = py + 8;
      n.hc = y;   // open or closed, the stack keeps this size: its list is a panel over the map (stackPanels), not part of the layout
    };
    // An open stack's list: a panel under the stack as wide as the map allows (up to PANW), one 44 px row per job (name, then
    // what it waits for, cut at the end), the first PAN_N rows and a "7 more" row until that row is tapped. It overlays the map,
    // so the running jobs stay where they were; the map grows only where the panel runs past its bottom.
    const stackPanels = () => {
      for (const n of g.nodes) {
        const s = n.stk;
        if (!s) continue;
        s.panel = null;
        if (!s.open || n.x == null) continue;
        const pw = Math.min(W, PANW), ax = Math.max(0, Math.min(W - pw, n.x + n.w / 2 - pw / 2)), ay = n.y + n.h + PNOTCH;
        const tx = 14, aw = pw - tx - 10;
        const show = s.all || s.items.length <= PAN_N + 1 ? s.items : s.items.slice(0, PAN_N);
        const rows = show.map((it, i) => {
          const nm = ell(it.name, FS2, 600, aw), room = aw - Math.ceil(tw(nm, FS2, 600)) - 8;
          return { id: it.id, name: it.name, wait: it.wait, nm, wt: room >= 40 ? ell(it.wait, FS2, 400, room) : "", wx: tx + Math.ceil(tw(nm, FS2, 600)) + 8, y: PPAD + i * PROW };
        });
        const more = s.items.length - show.length;
        const h = PPAD * 2 + (rows.length + (more ? 1 : 0)) * PROW;
        s.panel = { x: ax - n.x, y: ay - n.y, w: pw, h, tx, rows, more, moreY: PPAD + rows.length * PROW, cx: n.w / 2 };
        H = Math.max(H, ay + h + 2);
      }
    };
    const sizeChip = (n, maxW) => {
      if (n.stk) return sizeStack(n, maxW);
      const res = n.cls === "failed" || n.cls === "paused" ? 12 : 0, pad = maxW < 110 ? 9 : CPAD;   // narrow (stacked on a narrow job): less padding
      n.txx = pad; n.hx = 0; n.hxR = 0;
      const w1 = Math.ceil(tw(n.label, FS2, 600)), w2 = n.sub ? Math.ceil(tw(n.sub, FS2, 400)) : 0;
      n.w = Math.min(pad * 2 + res + Math.max(w1, w2), maxW);
      const aw = n.w - pad * 2 - res;
      const sub = n.sub && tw(n.sub, FS2, 400) > aw ? n.sub.replace(/^done (~)/, "$1") : n.sub;   // narrow: "done ~02:13" -> "~02:13"
      n.lines = [ell(n.label, FS2, 600, aw)]; n.t2s = sub ? ell(sub, FS2, 400, aw) : "";
      n.hc = n.sub ? 40 : 28;
    };
    const chipRows = (ns, wid) => {
      const cols = Math.max(1, Math.min(4, Math.floor((wid + CG) / (150 + CG)))), cw = (wid - (cols - 1) * CG) / cols;
      const rows = [];
      let cur = null;
      for (const n of ns) {
        sizeChip(n, cw); n.w = cw;
        const prev = cur && cur.ns[cur.ns.length - 1];
        const fits = cur && prev.cg === n.cg && cur.ns.length < cols;
        n.wrapDown = false;
        if (!fits) { cur = { ns: [], w: 0, h: 0 }; rows.push(cur); n.gapB = 0; } else { n.gapB = n.chev ? CG + 0.001 : CG; cur.w += CG; }
        cur.ns.push(n); cur.w += n.w; cur.h = Math.max(cur.h, n.hc);
      }
      return rows;
    };
    const chipHeight = (rows) => rows.reduce((s, r) => s + r.h, 0) + Math.max(0, rows.length - 1) * CRG;
    // Stacked chips: a queue that follows a running job sits on top of it, next-to-run lowest, a down chevron in each gap.
    const SG = 36, SGS = 18;  // gap between stacked chips: SG holds the chevron and the figures sitting on the box below; SGS just the chevron
    // gap under stacked chip i of l (top first): room for figures only when the box below (next chip, or the job itself) has some
    const gapU = (l, i, n) => { const b = i + 1 < l.length ? l[i + 1] : n; return b.sit && b.sit.length ? SG : l[i].stk ? 0 : SGS; };
    const stacks = new Map();
    for (const n of chips) if (n.anc && flow.some((f) => f.k === n.anc)) { if (!stacks.has(n.anc)) stacks.set(n.anc, []); stacks.get(n.anc).push(n); }
    for (const l of stacks.values()) l.sort((a, b) => b.si - a.si);   // top of the stack first
    const loose = chips.filter((n) => !(n.anc && stacks.has(n.anc)));
    // queue rows line up across stacks (next-to-run chips level with each other, and so on up): each level's gap is the
    // widest any stack needs there
    const lvGap = [];
    for (const n of flow) { const l = stacks.get(n.k); if (l) l.forEach((c, i) => { const v = l.length - 1 - i; lvGap[v] = Math.max(lvGap[v] || 0, gapU(l, i, n)); }); }
    const gapA = (l, i) => lvGap[l.length - 1 - i];
    const stackH = (n, wid) => {
      const l = stacks.get(n.k);
      if (!l) return n.sit && n.sit.length ? FIG_HEAD : 0;   // no stack: still leave room above the box for the figures sitting on it
      let h = 0;
      l.forEach((c, i) => { const iw = c.stk ? wid - 2 * TAB : wid; sizeChip(c, iw); c.w = iw; c.h = c.hc; h += c.h + gapA(l, i); });
      return h + (l[0].sit && l[0].sit.length ? FIG_HEAD : 0);   // room above for the figures sitting on the stack
    };
    const putStack = (n, x, yb) => {   // stack ends at yb (the job's top edge); returns its top
      const l = stacks.get(n.k);
      if (!l) return yb;
      let y = yb - l.reduce((s, c, i) => s + c.h + gapA(l, i), 0);
      const top = y;
      for (const [i, c] of l.entries()) {
        const g = gapA(l, i);
        c.x = x + (c.stk ? TAB : 0); c.y = y;
        const off = (c.h - 30) / 2;
        c.t1y = Math.round(c.sub ? off + 11 : c.h / 2 + 4); c.t2y = Math.round(off + 27);
        if (c.stk) { c.t1y = 15; c.t2y = 29; }   // a stack's header stays at its top when it opens
        const nx = l[i + 1];
        if (!c.stk && (!nx || nx.cg === c.cg)) caps.push({ k: "cs:" + c.k, chev: "d", x: x + c.w / 2, y: y + c.h + g / 2 });
        y += c.h + g;
      }
      return top;
    };
    const putChips = (rows, x0, y0, wid, center) => {
      let y = y0;
      if (center) {   // the block is centred as one, so its columns still line up row to row
        const rw = Math.max(...rows.map((r) => r.ns.reduce((t, n) => t + n.w + (n.gapB > 0 ? CG : 0), 0)));
        x0 += Math.max(0, (wid - rw) / 2);
      }
      for (const r of rows) {
        let x = x0;  // grid: every row starts on the same left edge so columns line up
        for (const n of r.ns) {
          x += n.gapB > 0 ? CG : 0;
          if (n.gapB > CG) caps.push({ k: "ch:" + n.k, chev: "r", x: x - CG / 2, y: y + r.h / 2 });
          if (n.wrapDown) caps.push({ k: "ch:" + n.k, chev: "d", x: x + 14, y: y - CRG / 2 });
          n.x = x; n.y = y; n.h = r.h; x += n.w;
          const off = (r.h - 30) / 2;
          n.t1y = Math.round(n.sub ? off + 11 : r.h / 2 + 4); n.t2y = Math.round(off + 27);
          if (n.stk) { n.t1y = 15; n.t2y = 29; }
        }
        y += r.h + CRG;
      }
    };
    if (!vertical) {
      let maxH = 0;
      const cols = layers.map((l, ci) => {
        const ns = flow.filter((n) => n.layer === l);
        for (const n of ns) {
          n.w = colW;
          if (n.shape === "ptag") n.w = Math.min(colW, n.txx + Math.ceil(tw(n.label, FS1, 600)) + 8);
          fitNode(n);
          n.h = n.shape === "gauge" ? L : Math.max(hOf(n) + n.hx + n.hb, sum(n.out) + ROWGAP, sum(n.in) + ROWGAP);
          n.hxR = n.hx;
        }
        let h = ns.length ? ns.reduce((s, n) => s + n.h + stackH(n, colW), 0) + (ns.length - 1) * ROWGAP : 0, rows = null;
        if (l === 3 && loose.length) { rows = chipRows(loose, colW); h += (ns.length ? GAPL : 0) + chipHeight(rows); }   // no caption of its own: the chips sit under "Jobs"
        maxH = Math.max(maxH, h);
        return { l, ci, ns, h, rows };
      });
      for (const c of cols) {
        const x = colX(c.ci);
        let y = c.ns.length || !c.rows ? CAP + (maxH - c.h) / 2 : CAP;
        for (const n of c.ns) { const sh = stackH(n, colW); if (sh) putStack(n, x, y + sh); n.x = x; n.y = y + sh; y += sh + n.h + ROWGAP; }
        if ((c.ns.length || c.rows) && c.l !== 4) caps.push({ k: "c" + c.l, text: LAYER_NAMES[c.l], x, y: 12, anchor: "start" });
        if (c.rows) putChips(c.rows, x, c.ns.length ? y - ROWGAP + GAPL : CAP, colW, false);
      }
      H = CAP + maxH;
      // project tags sit level with their agents, so a project and its work read as one cluster
      const c0 = cols.find((c) => c.l === 0);
      if (c0) {
        let prev = CAP - ROWGAP;
        for (const n of c0.ns) {
          const ch = n.out.map((e) => e.to), mid = ch.length ? ch.reduce((s, c) => s + c.y + c.h / 2, 0) / ch.length : n.y + n.h / 2;
          n.y = Math.max(mid - n.h / 2, prev + ROWGAP); prev = n.y + n.h;
        }
        H = Math.max(H, prev);
      }
      // each session's subagents and tasks sit level with that session, so they read as its own
      const c2 = cols.find((c) => c.l === 2);
      if (c2) {
        const groups = [];
        for (const n of c2.ns) {
          const par = n.in.length ? n.in[0].from : null;
          if (groups.length && groups[groups.length - 1].par === par) groups[groups.length - 1].ns.push(n); else groups.push({ par, ns: [n] });
        }
        let prev = CAP - ROWGAP - 8;
        for (const gp of groups) {
          const gh = gp.ns.reduce((s, n) => s + n.h, 0) + (gp.ns.length - 1) * ROWGAP;
          const mid = gp.par ? gp.par.y + gp.par.h / 2 : prev + gh / 2;
          let y = Math.max(mid - gh / 2, prev + ROWGAP + 8);
          for (const n of gp.ns) { n.y = y; y += n.h + ROWGAP; }
          prev = y - ROWGAP;
        }
        H = Math.max(H, prev);
      }
    } else {
      let y = 0, bottom = 0;   // bottom: lowest edge of everything above the current layer
      const GG = 56;   // phone: the gauges always sit exactly this far under whatever is above them (the running jobs), however the map above changes
      // top to bottom: agents, helpers, JOBS (failed / unanchored queued chips first, then the running jobs), machine. Only running jobs sit right above the gauges.
      const sets = [0, 1, 2, 3, 4].map((l) => ({ id: "c" + l, text: LAYER_NAMES[l], l, ns: flow.filter((n) => n.layer === l), chips: l === 3 ? loose : [] }));
      for (const s of sets) {
        const ns = s.ns;
        if (!ns.length && !s.chips.length) continue;
        if (s.l === 4) y = bottom + GG;
        let yTop = y;
        if (s.chips.length) {   // chips (no caption of their own) sit under the "Jobs" caption, above the running boxes
          const crows = chipRows(s.chips, W);
          putChips(crows, 0, y + CAP, W, true);
          caps.push({ k: s.id, text: s.text, x: 0, y: y + 12, anchor: "start" });
          if (!ns.length) { bottom = y + CAP + chipHeight(crows); y = bottom + GAPL; continue; }
          yTop = y + chipHeight(crows) + 36;   // the running boxes start 36 px under the chips (yy = yTop + CAP)
        }
        if (s.l === 3) {
          // running jobs: one gauge column each, narrower when there are more columns than gauges. Jobs of one column stand on
          // each other, all the same height, the lowest ones level right above the gauges
          const cm = new Map();
          for (const n of ns) { const k = n.ck || n.k; if (!cm.has(k)) cm.set(k, []); cm.get(k).push(n); }
          const cols = [...cm.values()], per = Math.max(gc, cols.length), nw = (W - (per - 1) * ROWGAP) / per;
          const x0 = (W - cols.length * nw - (cols.length - 1) * ROWGAP) / 2;
          cols.forEach((col, i) => { for (const n of col) { n.w = nw; n.x = x0 + i * (nw + ROWGAP); fitNode(n); } });
          const h = Math.max(...ns.map((n) => hOf(n) + n.hx + n.hb)), hx = Math.max(...ns.map((n) => n.hx));
          for (const col of cols) {
            // bottom up, jobs with a queue on them last, so a queue (it stands on its own job) splits the column as little as possible
            const up = [...col.filter((n) => !stacks.has(n.k)), ...col.filter((n) => stacks.has(n.k))];
            let u = 0;
            up.forEach((n, i) => {
              n.h = h; n.hxR = hx; n.up = u += h;   // up: from the row's bottom edge to this box's top edge
              // (the top box needs no headroom for figures alone: the caption line and the gap above it already leave it)
              if (i < up.length - 1 || stacks.has(n.k)) u += stackH(n, nw);
              if (i < up.length - 1) u += ROWGAP;
            });
            col.top = u;
          }
          bottom = yTop + CAP + Math.max(...cols.map((col) => col.top));
          for (const col of cols) for (const n of col) { n.y = bottom - n.up; n.yb = bottom; n.mates = col; putStack(n, n.x, n.y); }
          if (!s.chips.length) caps.push({ k: s.id, text: s.text, x: 0, y: y + 12, anchor: "start" });
          y = bottom + GAPL;
          continue;
        }
        const per = s.l === 4 ? gc : 2, nw = (W - (per - 1) * ROWGAP) / per;
        for (const n of ns) n.span = 1;   // two by two; an odd last card is centred (below)
        let r = 0, c = 0;
        for (const n of ns) {
          if (c + n.span > per) { r++; c = 0; }
          n.row = r; n.col = c; c += n.span;
          if (c >= per) { r++; c = 0; }
        }
        const rows = Math.max(...ns.map((n) => n.row)) + 1;
        ns.forEach((n) => {
          // a lone or odd last node is centred; a column is the same width in every row
          const occ = ns.filter((x) => x.row === n.row).reduce((t, x) => t + x.span, 0);
          const rowW = occ * nw + (occ - 1) * ROWGAP;
          n.w = n.span * nw + (n.span - 1) * ROWGAP; n.x = (W - rowW) / 2 + n.col * (nw + ROWGAP); n.lastRow = n.row === rows - 1;
          fitNode(n);
        });
        // every node of a row takes the tallest height of that row, so rows align and text baselines match
        const rh = [], rhx = [];
        for (let r = 0; r < rows; r++) {
          const rn = ns.filter((n) => n.row === r);
          rh[r] = Math.max(...rn.map((n) => hOf(n) + n.hx + n.hb)); rhx[r] = Math.max(...rn.map((n) => n.hx));
        }
        let yy = yTop + (s.l === 4 ? 0 : CAP);   // the machine gauges carry no caption: no room reserved for one
        const rowY = rh.map((h) => { const v = yy; yy += h + ROWGAP; return v; });
        for (const n of ns) { n.h = rh[n.row]; n.y = rowY[n.row]; n.hxR = rhx[n.row]; }
        if (s.l !== 4) caps.push({ k: s.id, text: s.text, x: Math.min(...ns.map((n) => n.x)), y: y + 12, anchor: "start" });
        bottom = yy - ROWGAP;
        y = bottom + GAPL;
      }
      H = y - GAPL;
    }
    // text baselines: name on top, state at the bottom of the content block, both centred in the box
    for (const n of g.nodes) {
      if (n.shape === "chip") continue;
      if (n.shape === "gauge") { n.t1y = vertical ? 38 : 26; n.t2y = vertical ? 54 : 42; continue; }
      if (n.shape === "ptag") { n.t1y = Math.round(n.h / 2 + 5 - (n.hx ? 8 : 0)); n.t2y = 0; continue; }
      // name block centred above any subagent rows; a box with rows uses its own name height, not its row's (a neighbour's
      // two-line name would otherwise push this name up past the top edge)
      const h1 = hOf(n), B = h1 + (n.hb ? n.hx : n.hxR), off = Math.max(0, (n.h - n.hb - B) / 2);
      n.t1y = Math.round(off + h1 / 2 - 3); n.t2y = Math.round(off + B - 8);
      if (n.frac != null) n.t2y -= 5;   // the state line clears the progress bar (~4px); the name keeps its place under the top edge
    }
    // Slot each edge along its node's edge (sorted by the other end, so bands cross as little as possible).
    // Gauge inputs pack from the bar's start with no gaps, so each band lands exactly on its own segment.
    const ctr = (n) => vertical ? n.x + n.w / 2 : n.y + n.h / 2;
    for (const n of g.nodes) {
      const size = vertical ? n.w : n.h, base = vertical ? n.x : n.y;
      // phone: the jobs of one column share its width, so their bands run down side by side
      const out = vertical && n.mates ? (n.mates[0] === n ? n.mates.flatMap((x) => x.out) : []) : n.out;
      for (const [es, end, other] of [[out, "sa", "to"], [n.in, "ta", "from"]]) {
        const gauge = n.shape === "gauge" && end === "ta";
        es.sort((a, b) => ctr(a[other]) - ctr(b[other]));
        const tot = es.reduce((t, e) => t + e.w, 0), gap = gauge ? 0 : Math.max(0, Math.min(EDGEGAP, (size - 8 - tot) / Math.max(1, es.length - 1)));
        let p = gauge ? BAR0 : (size - tot - gap * Math.max(0, es.length - 1)) / 2;
        for (const e of es) { const w = gauge ? (e.sw || e.w) : e.w; e[end] = base + p + w / 2; p += w + gap; }
      }
      if (n.shape === "gauge") {
        n.cap = usable;
        n.segs = n.in.filter((e) => e.band).map((e) => ({ k: e.k, off: Math.round((e.ta - (e.sw || e.w) / 2 - base) * 10) / 10, len: Math.round((e.sw || e.w) * 10) / 10, color: e.color, est: !!e.est, hatch: !!e.hatch }));
      }
    }
    // wide: a line that would skip a column (a project straight to a job no agent started) is not drawn: it could only get
    // there by going around the boxes in between, and the job's colour already says which project it belongs to
    const colOf = (n) => layers.indexOf(n.layer);
    for (const e of g.edges) {
      if (!vertical) {
        if (!e.band && colOf(e.to) - colOf(e.from) >= 2) { e.skip = true; continue; }
        const sx = e.from.x + e.from.w, tx = e.to.x, dx = (tx - sx) / 2;
        e.d = `M${rnd(sx)} ${rnd(e.sa)}C${rnd(sx + dx)} ${rnd(e.sa)},${rnd(tx - dx)} ${rnd(e.ta)},${rnd(tx)} ${rnd(e.ta)}` + (e.to.shape === "gauge" ? `L${rnd(tx + 2)} ${rnd(e.ta)}` : "");
      } else if (!e.band) {
        e.skip = true;   // phone: no "started by" lines; a job wears its agent's colour, which says the same
      } else {
        // band: starts under the lowest box of the running job's column (never behind a box or a waiting stack) and goes
        // straight into the gap above the gauges; the sideways move happens only there
        const sy = e.from.yb, ey = e.to.y, a = Math.min(6, (ey - sy) / 4), my = (sy + ey) / 2;
        e.d = `M${rnd(e.sa)} ${rnd(sy)}L${rnd(e.sa)} ${rnd(sy + a)}C${rnd(e.sa)} ${rnd(my)},${rnd(e.ta)} ${rnd(my)},${rnd(e.ta)} ${rnd(ey - a)}L${rnd(e.ta)} ${rnd(ey + 2)}`;
      }
    }
    if (!vertical && extra < 240) {
      // wide: a thick band's stroke edges must stay inside the gap between the two columns (never behind the jobs or the gauges)
      const bad = g.edges.some((e) => {
        if (!e.band) return false;
        const sx = e.from.x + e.from.w, tx = e.to.x, dx = (tx - sx) / 2;
        for (let i = 0; i <= 24; i++) {
          const t = i / 24, u = 1 - t;
          const x = u * u * u * sx + 3 * u * u * t * (sx + dx) + 3 * u * t * t * (tx - dx) + t * t * t * tx;
          const ddx = 3 * (u * u * dx + 2 * u * t * (tx - dx - sx - dx) + t * t * dx), ddy = 6 * u * t * (e.ta - e.sa);
          const nx = Math.abs(ddy) / (Math.hypot(ddx, ddy) || 1) * e.w / 2;
          if (x - nx < sx - 0.5 || x + nx > tx + 0.5) return true;
        }
        return false;
      });
      if (bad) return layout(g, W, extra + 8);
    }
    if (false && vertical && extra < 160) {   // phone: the gap above the gauges is fixed (GG); bands never grow it
      // a thick band moving sideways inside the gap above the gauges must stay inside the gap (stroke edges, not just the centre line)
      const bad = g.edges.some((e) => {
        if (!e.band || Math.abs(e.sa - e.ta) < 0.5) return false;
        const sy = e.from.y + e.from.h, ey = e.to.y, a = Math.min(6, (ey - sy) / 4), y0 = sy + a, y1 = ey - a, my = (sy + ey) / 2;
        for (let i = 0; i <= 24; i++) {
          const t = i / 24, u = 1 - t;
          const y = u * u * u * y0 + 3 * u * u * t * my + 3 * u * t * t * my + t * t * t * y1;
          const dx = 6 * u * t * (e.ta - e.sa), dy = 3 * (u * u * (my - y0) + t * t * (y1 - my)), ny = Math.abs(dx) / (Math.hypot(dx, dy) || 1) * e.w / 2;
          if (y - ny < sy + 1 || y + ny > ey - 1) return true;
        }
        return false;
      });
      if (bad) return layout(g, W, extra + 8);
    }
    g.edges = g.edges.filter((e) => !e.skip);
    // stick figures: right end of the job's top edge, one slot each, side by side; too many collapse into "+N"
    const figs = [], waitAt = new Set(), usedF = new Set();
    for (const n of g.nodes) {
      if (!n.sit || !n.sit.length || n.x == null || n.y == null) continue;
      for (const s of n.sit) waitAt.add(s.id);
      const room = Math.max(1, Math.min(FIG_MAX, Math.floor((n.w - 34) / FIG_STEP)));
      const hid = n.sit.length > room ? n.sit.slice(room - 1) : [], shown = hid.length ? n.sit.slice(0, room - 1) : n.sit;
      const at = (i) => Math.round((n.x + n.w - 22 - i * FIG_STEP) * 10) / 10;
      const last = shown.length + (hid.length ? 1 : 0) - 1, half = FIG_STEP / 2;   // hit area: 22 px each side, or half the step where a neighbour stands
      shown.forEach((s, i) => figs.push({ k: usedF.has(s.id) ? `f:${s.id}>${n.k}` : (usedF.add(s.id), `f:${s.id}`), tk: n.k, aid: s.id, x: at(i), y: Math.round(n.y * 10) / 10, hl: i < last ? half : 22, hr: i > 0 ? half : 22, color: s.color, title: `${s.name} is waiting for ${s.job}`, nav: { t: "agent", id: s.id } }));
      if (hid.length) figs.push({ k: `f:+>${n.k}`, x: at(shown.length) - 3, y: Math.round(n.y * 10) / 10, hl: 22, hr: half + 1.5, more: hid.length, title: hid.map((s) => `${s.name} is waiting for ${s.job}`).join("; "), nav: n.nav });
    }
    // every agent has a figure in its card; while the agent waits for a job (shown on the map) the figure is out on that job and the card keeps an empty dashed spot
    const ST = { idle: "idle", done: "done", working: "work", needs: "needs" };
    for (const n of g.nodes) {
      if (n.shape !== "agent" || n.x == null || n.y == null) continue;
      const aid = n.k.slice(2);
      n.away = waitAt.has(aid);
      if (!n.away) figs.push({ k: `f:${aid}`, aid, home: true, st: n.cls === "working" && /^Compacting/.test(n.sub || "") ? "compact" : n.cls === "working" && /^Thinking/.test(n.sub || "") ? "think" : ST[n.cls] || "idle", sc: vertical ? PH_SC : 1, x: Math.round((n.x + n.w - (vertical ? PH_FIGCX : FIGCX)) * 10) / 10, y: Math.round((n.y + n.h - (n.hb || 0) - 7) * 10) / 10, color: n.color, title: `${n.label}: ${n.sub || ""}`, nav: n.nav });
    }
    if (!vertical) wideGap.set(W, Math.max(wideGap.get(W) || 0, extra));
    stackPanels();
    return { vertical, H: Math.ceil(H), caps, figs };
  }

  // ---------- 3. draw in place: keyed elements, CSS transitions, fade in / out
  const el = (tag, attrs, parent) => { const e = document.createElementNS(NS, tag); for (const k in attrs) e.setAttribute(k, attrs[k]); if (parent) parent.appendChild(e); return e; };
  const nodeEls = new Map(), edgeEls = new Map(), capEls = new Map(), figEls = new Map(), panEls = new Map();   // panEls: stack key -> its open list panel
  let snap = window.__lastStatus || null, curMode = null, lastSig = "", lastW = 0, raf = 0;

  const drop = (map, key, e) => { map.delete(key); e.classList.add("exit"); setTimeout(() => e.remove(), 550); };
  const born = (e) => { e.classList.add("ent"); requestAnimationFrame(() => requestAnimationFrame(() => { e.classList.remove("ent"); if (window.sheetFonts) window.sheetFonts(); })); };   // absent only in a page stored before this build, which loads its fonts itself

  const PX = 6;   // progress bar inset from a job box's left/right edges
  function makeNode(n) {
    const gr = el("g", { class: "mn", tabindex: "0", role: "button" }, gNodes);
    const ne = { g: gr, title: el("title", {}, gr), bg: el("rect", { class: "bg" }, gr), hatch: el("rect", { class: "hatch" }, gr), halo: el("rect", { class: "halo" }, gr),
      stripe: el("rect", { class: "stripe", width: 4, rx: 2 }, gr), track: el("rect", { class: "track", rx: 3 }, gr), segG: el("g", {}, gr), segs: new Map(),
      ptrack: el("rect", { class: "ptrack", x: PX, height: 4, rx: 2 }, gr), prog: el("rect", { class: "prog", x: PX, height: 4, rx: 2 }, gr), dot: el("circle", { class: "dot", r: 4 }, gr), ul: el("line", { class: "ul" }, gr) };
    const gl = el("g", { class: "glyph" }, gr);
    ne.gl = gl; el("path", { class: "gx", d: "M-4 -4L4 4M4 -4L-4 4" }, gl);
    el("rect", { class: "gp", x: -4, y: -4.5, width: 2.8, height: 9, rx: 0.8 }, gl); el("rect", { class: "gp", x: 1.2, y: -4.5, width: 2.8, height: 9, rx: 0.8 }, gl);
    ne.tx = el("g", { class: "tx" }, gr);
    ne.t1 = el("text", { class: "t1" }, ne.tx); ne.t1b = el("text", { class: "t1" }, ne.tx); ne.t2 = el("text", { class: "t2" }, ne.tx);
    gr.style.transform = `translate(${n.x}px, ${n.y}px)`;
    ne.nav = n.nav;
    gr.addEventListener("click", () => go(ne.nav));
    gr.addEventListener("keydown", (ev) => { if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); go(ne.nav); } });
    born(gr);
    return ne;
  }

  // an open stack's list: a panel in the top layer, hung from the stack by a notch, in the stack's dashed outline and hue stripe;
  // a row opens its job, the "N more" row shows the rest in place, a tap on the panel's empty edge does nothing
  function drawPanel(n, seenP) {
    const p = n.stk.panel, k = n.stk.k;
    seenP.add(k);
    let pe = panEls.get(k);
    if (!pe) { pe = { g: el("g", { class: "mskp" }, gOver) }; panEls.set(k, pe); pe.g.addEventListener("click", (ev) => ev.stopPropagation()); }
    pe.g.style.setProperty("--hue", n.color);
    pe.g.setAttribute("transform", `translate(${rnd(n.x + p.x)} ${rnd(n.y + p.y)})`);
    const pk = JSON.stringify(p);
    if (pe.k === pk) return;
    pe.k = pk;
    pe.g.textContent = "";
    const N = PNOTCH, cx = rnd(p.cx - p.x);
    el("rect", { class: "pbg", x: 0, y: 0, width: p.w, height: p.h, rx: 4 }, pe.g);
    el("path", { class: "pnotch", d: `M${cx - N} 0.5L${cx} ${-N + 0.5}L${cx + N} 0.5` }, pe.g);
    el("rect", { class: "stripe", x: 0, y: 6, width: 4, height: Math.max(0, p.h - 12), rx: 2 }, pe.g);
    const row = (cls, y, nav, title) => {
      const r = el("g", { class: cls, role: "button", tabindex: "0" }, pe.g);
      el("rect", { class: "hit", x: 0, y, width: p.w, height: PROW }, r);
      el("title", {}, r).textContent = title;
      const act = (ev) => { ev.stopPropagation(); nav(); };
      r.addEventListener("click", act);
      r.addEventListener("keydown", (ev) => { if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); act(ev); } });
      return r;
    };
    p.rows.forEach((r, i) => {
      const g = row("msr", r.y, () => go({ t: "job", id: r.id }), `${r.name}: ${r.wait}`);
      g.dataset.name = r.name; g.dataset.wait = r.wait;
      if (i) el("line", { class: "mhsep", x1: p.tx, x2: p.w - 10, y1: r.y, y2: r.y }, g);
      el("text", { class: "t1", x: p.tx, y: r.y + PROW / 2 + 4 }, g).textContent = r.nm;
      if (r.wt) el("text", { class: "t2", x: r.wx, y: r.y + PROW / 2 + 4 }, g).textContent = r.wt;
    });
    if (p.more) {
      const g = row("msr more", p.moreY, () => { ui.open.add(k + "|all"); lastSig = ""; schedule(); }, `Show the other ${p.more} waiting jobs`);
      el("line", { class: "mhsep", x1: p.tx, x2: p.w - 10, y1: p.moreY, y2: p.moreY }, g);
      el("text", { class: "t1", x: p.tx, y: p.moreY + PROW / 2 + 4 }, g).textContent = `${p.more} more`;
    }
  }

  function drawSegs(ne, n) {
    const seen = new Set();
    for (const s of n.segs || []) {
      seen.add(s.k);
      let r = ne.segs.get(s.k);
      if (!r) {
        r = { m: el("rect", { class: "seg" }, ne.segG), o: el("rect", { class: "seg ov" }, ne.segG) };
        ne.segs.set(s.k, r); born(r.m); born(r.o);
      }
      const tr = n.vertical ? `translate(${s.off}px, ${BAR0}px)` : `translate(${BAR0}px, ${s.off}px)`;
      const w = n.vertical ? s.len : BAR, h = n.vertical ? BAR : s.len;
      for (const e of [r.m, r.o]) { e.style.transform = tr; e.style.width = w + "px"; e.style.height = h + "px"; }
      r.m.style.fill = s.hatch ? GREY : s.color; r.m.style.opacity = s.hatch ? 0.25 : s.est ? 0.4 : 0.9;
      r.o.style.fill = s.hatch ? "url(#map-hatch)" : s.est ? "url(#map-est)" : "none";
    }
    for (const [k, r] of [...ne.segs]) if (!seen.has(k)) { ne.segs.delete(k); for (const e of [r.m, r.o]) { e.classList.add("exit"); setTimeout(() => e.remove(), 550); } }
  }

  function draw(g, lay, W) {
    // edges
    const seenE = new Set();
    for (const e of g.edges) {
      seenE.add(e.k);
      let p = edgeEls.get(e.k);
      if (!p) { p = el("path", { class: "me" }, e.est ? gBandsEst : e.band ? gBands : gEdges); edgeEls.set(e.k, p); p.setAttribute("d", e.d); p.style.setProperty("d", `path("${e.d}")`); born(p); }
      p.setAttribute("d", e.d); p.style.setProperty("d", `path("${e.d}")`);
      p.style.stroke = e.stroke || e.color; p.style.strokeWidth = e.w.toFixed(1); p.style.opacity = e.op;
      p.classList.toggle("flow", !!e.flow);
      p.style.transition = "d .5s ease, opacity .5s, stroke-width .5s";
    }
    for (const [k, p] of [...edgeEls]) if (!seenE.has(k)) drop(edgeEls, k, p);
    // nodes
    const seenN = new Set(), seenP = new Set();
    for (const n of g.nodes) {
      seenN.add(n.k);
      let ne = nodeEls.get(n.k);
      if (!ne) { ne = makeNode(n); nodeEls.set(n.k, ne); }
      ne.nav = n.nav;
      const sh = n.shape, rounded = sh === "agent" || sh === "sub", gauge = sh === "gauge";
      ne.g.setAttribute("class", `mn sh-${sh} ${n.cls}${n.extra ? " " + n.extra : ""}${ne.g.classList.contains("ent") ? " ent" : ""}`);
      ne.g.style.setProperty("--hue", n.color);
      ne.g.style.transform = `translate(${Math.round(n.x * 10) / 10}px, ${Math.round(n.y * 10) / 10}px)`;
      const rx = sh === "agent" ? 12 : sh === "sub" ? 8 : 4;   // one radius per kind
      for (const r of [ne.bg, ne.halo, ne.hatch]) { r.style.width = n.w + "px"; r.style.height = n.h + "px"; r.setAttribute("rx", rx); }
      // stripe in the project hue (inset on rounded shapes so it stays inside the curve)
      ne.stripe.setAttribute("x", rounded ? 8 : 0); const sy0 = sh === "chip" ? 6 : 8; ne.stripe.setAttribute("y", sy0); ne.stripe.style.height = Math.max(0, n.h - 2 * sy0) + "px";
      // gauge bar track
      if (gauge) {
        ne.track.setAttribute("x", n.vertical ? BAR0 : BAR0); ne.track.setAttribute("y", BAR0);
        ne.track.style.width = (n.vertical ? n.cap : BAR) + "px"; ne.track.style.height = (n.vertical ? BAR : n.cap) + "px";
      }
      drawSegs(ne, n);
      // progress bar along the bottom edge (running jobs only)
      // (inset PX from the sides and 3px from the bottom; the track shows the part still to do)
      if (n.frac != null) {
        const tw = Math.max(0, n.w - 2 * PX);
        ne.ptrack.style.display = ne.prog.style.display = "block";
        ne.ptrack.setAttribute("y", n.h - 7); ne.prog.setAttribute("y", n.h - 7);
        ne.ptrack.style.width = tw + "px"; ne.prog.style.width = tw * n.frac + "px";
      } else ne.ptrack.style.display = ne.prog.style.display = "none";
      // project tag: hue dot + underline
      if (sh === "ptag") {
        const cy = n.t1y - 5, last = n.t1y + (n.lines.length > 1 ? 16 : 0);
        ne.dot.setAttribute("cx", 6); ne.dot.setAttribute("cy", cy);
        const tw0 = Math.max(...n.lines.map((l) => tw(l, FS1, 600)));
        ne.ul.setAttribute("x1", n.txx); ne.ul.setAttribute("x2", n.txx + tw0); ne.ul.setAttribute("y1", last + 5); ne.ul.setAttribute("y2", last + 5);
      }
      ne.gl.style.transform = `translate(${n.w - (sh === "chip" ? 14 : 24)}px, ${n.h / 2}px)`;
            const two = n.lines.length > 1;
      ne.t1.textContent = n.lines[0]; ne.t1b.textContent = two ? n.lines[1] : ""; ne.t1b.style.display = two ? "" : "none";
      ne.t2.textContent = n.t2s || "";
      for (const t of [ne.t1, ne.t1b, ne.t2]) t.setAttribute("x", n.txx);
      // machine boxes: the same hardware picture as the Now tab's cards, left of the name
      if (gauge && n.icon) {
        if (!ne.icon) {
          const src = [...document.querySelectorAll(".mini .mlabel svg.part")].find((s) => s.parentElement.textContent.trim().startsWith(n.icon));
          if (src) { ne.icon = src.cloneNode(true); ne.icon.removeAttribute("class"); ne.g.insertBefore(ne.icon, ne.tx); }
        }
        if (ne.icon) {   // right-hand end of the box, level with the name
          const z = n.vertical ? ICON : ICON_W;
          for (const [a, v] of [["width", z], ["height", z], ["x", n.w - z - 8], ["y", n.vertical ? n.t1y - 15 : 10]]) ne.icon.setAttribute(a, v);
        }
      }
      // agents: the Claude mark at the right end opens that session (claude.ai/code), like the agent cards on the Now tab
      if (n.chat) {   // a local session: the chip mark where the Claude one is; it opens the chat
        if (!ne.chat) {
          ne.chat = el("g", { class: "mopen mchat", tabindex: "0", role: "button" }, ne.g);
          el("title", {}, ne.chat).textContent = "Open chat";
          el("rect", { class: "hit", x: -22, y: -22, width: 44, height: 44, rx: 6 }, ne.chat);
          el("g", { transform: "scale(0.66)", "stroke-width": "2.2", "stroke-linecap": "round" }, ne.chat).innerHTML = window.CHIP_SHAPES;
          const id = n.chat;
          ne.chat.addEventListener("click", (ev) => { ev.stopPropagation(); window.openChat(id); });
          ne.chat.addEventListener("keydown", (ev) => { ev.stopPropagation(); if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); window.openChat(id); } });
        }
        ne.chat.setAttribute("aria-label", "Open chat with " + n.label);
        ne.chat.setAttribute("transform", `translate(${n.w - 20} ${(n.h - n.hb) / 2})`);
      } else if (ne.chat) { ne.chat.remove(); ne.chat = null; }
      if (n.open) {
        if (!ne.open) {
          ne.open = el("a", { class: "mopen", target: "_blank", rel: "noopener" }, ne.g);
          el("title", {}, ne.open).textContent = "Open in Claude";
          ne.openHit = el("rect", { class: "hit", x: -22, y: -22, width: 44, height: 44, rx: 6 }, ne.open);   // 44 px; the mark stays 28
          const sp = el("g", { transform: "scale(0.62)" }, ne.open);
          for (const [a, l] of SPARK_RAYS) {
            const r = a * Math.PI / 180;
            el("line", { x1: 0.6 * Math.sin(r), y1: -0.6 * Math.cos(r), x2: (l - 1.2) * Math.sin(r), y2: -(l - 1.2) * Math.cos(r) }, sp);
          }
          ne.open.addEventListener("click", (ev) => ev.stopPropagation());
          ne.open.addEventListener("keydown", (ev) => ev.stopPropagation());
        }
        ne.open.setAttribute("href", n.open);
        ne.open.setAttribute("aria-label", "Open " + n.label + " in Claude");
        const ocy = (n.h - n.hb) / 2 + (n.shape === "agent" ? 0 : 10), otop = Math.max(-22, -ocy);   // agents: no face above it, so centred
        ne.open.setAttribute("transform", `translate(${n.w - 20} ${ocy})`);   // 20 px in: its 44 px hit area ends 2 px past the card, inside the map's clip
        ne.openHit.setAttribute("y", otop); ne.openHit.setAttribute("height", Math.min(44, n.h - ocy - otop));   // the hit area stays inside the card's height
      } else if (ne.open) { ne.open.remove(); ne.open = null; }
      if (sh === "agent") {   // a desk and chair for the agent's figure
        if (!ne.desk) { ne.desk = el("g", { class: "mdesk" }, ne.g); ne.desk.innerHTML = DESK; }
        ne.desk.setAttribute("transform", `translate(${n.w - (n.vertical ? PH_FIGCX : FIGCX)} ${n.h - n.hb - 7}) scale(${n.vertical ? 1.625 * PH_SC : 1.625})`);
        ne.desk.classList.toggle("tuck", !!n.away);
      }
      if (n.fig && n.shape === "agent") { if (ne.fig) { ne.fig.remove(); ne.fig = null; ne.figK = null; } }   // its stick figure shows the state
      else if (n.fig) {
        if (!ne.fig) ne.fig = el("g", {}, ne.g);
        if (ne.figK !== n.fig) { ne.fig.innerHTML = FIGS[n.fig]; ne.figK = n.fig; ne.fig.setAttribute("class", "mfig f-" + n.fig); }
        ne.fig.setAttribute("transform", `translate(${n.w - 17} ${n.open ? (n.h - n.hb) / 2 - 9 : (n.h - n.hb) / 2}) scale(1)`);
      }
      // subagents and background tasks of this session, one row each
      const hk = n.hrows && n.hrows.length ? JSON.stringify([n.w, n.h, n.hb, n.txx, n.hrows.map((r) => [r.s, r.cls, r.fig])]) : "";
      if (ne.hk !== hk) {
        ne.hk = hk;
        if (ne.hl) { ne.hl.remove(); ne.hl = null; }
        if (hk) {
          ne.hl = el("g", { class: "mhl" }, ne.g);
          const y0 = n.h - n.hb + HB0 / 2;
          el("line", { class: "mhsep", x1: n.txx, x2: n.w - 10, y1: y0, y2: y0 }, ne.hl);
          n.hrows.forEach((r, i) => {
            const cy = y0 + HB0 / 2 + i * HR + HR / 2;
            const row = el("g", { class: "mhr " + r.cls }, ne.hl);
            if (r.fig) { const f = el("g", { class: "mfig f-" + r.fig, transform: `translate(${n.txx + 7} ${cy}) scale(0.6)` }, row); f.innerHTML = FIGS[r.fig]; }
            el("text", { class: "t2", x: n.txx + 20, y: cy + 4 }, row).textContent = r.s;
            el("title", {}, row).textContent = r.t + " – " + r.tip;
          });
        }
      }
      // a waiting stack: one pip per job (a gap between stages); its open list is a panel drawn over the map (below)
      const sk = n.stk ? JSON.stringify([n.w, n.txx, n.stk.pipXY]) : "";
      if (ne.sk !== sk) {
        ne.sk = sk;
        if (ne.sl) { ne.sl.remove(); ne.sl = null; }
        if (sk) {
          ne.sl = el("g", { class: "msk" }, ne.g);
          for (const [x, y] of n.stk.pipXY) el("circle", { class: "pip", cx: x, cy: y, r: 2.2 }, ne.sl);
        }
      }
      if (n.stk && n.stk.panel) drawPanel(n, seenP);
      if (n.stk) ne.g.setAttribute("aria-expanded", n.stk.open ? "true" : "false");
      ne.t1.setAttribute("y", n.t1y); ne.t1b.setAttribute("y", n.t1y + 16); ne.t2.setAttribute("y", n.t2y); ne.t2.style.display = n.sub ? "" : "none";
      const say = n.tip || n.sub;
      ne.title.textContent = n.label + (say ? " – " + say : "");
      ne.g.setAttribute("aria-label", n.label + (say ? ", " + say : "") + (n.nav && n.nav.t === "expand" ? "" : ". Show details"));
    }
    for (const [k, ne] of [...nodeEls]) if (!seenN.has(k)) drop(nodeEls, k, ne.g);
    for (const [k, pe] of [...panEls]) if (!seenP.has(k)) { panEls.delete(k); pe.g.remove(); }
    // captions
    const seenC = new Set();
    for (const c of lay.caps) {
      seenC.add(c.k);
      let t = capEls.get(c.k);
      if (c.chev) {
        if (!t) { t = el("path", { class: "chev" }, gCaps); capEls.set(c.k, t); }
        t.setAttribute("d", c.chev === "d" ? "M-3.5 -2L0 2L3.5 -2" : "M-2 -3.5L2 0L-2 3.5");
        t.style.transform = `translate(${rnd(c.x)}px, ${rnd(c.y)}px)`;
        continue;
      }
      if (!t) { t = el("text", { class: "cap" }, gCaps); capEls.set(c.k, t); }
      t.setAttribute("x", c.x); t.setAttribute("y", c.y); t.textContent = c.text;
    }
    for (const [k, t] of [...capEls]) if (!seenC.has(k)) { capEls.delete(k); t.remove(); }
    // stick figures (agents waiting on a job): keyed, they glide with their box
    const seenF = new Set();
    for (const f of lay.figs || []) {
      seenF.add(f.k);
      let fe = figEls.get(f.k);
      if (!fe) {
        const gr = el("g", { class: "mws", tabindex: "0", role: "button" }, gFigs);
        fe = { g: gr, title: el("title", {}, gr), nav: null };
        if (f.more) {
          el("rect", { class: "hit", x: -8, y: -21, width: 24, height: 27 }, gr);   // sized below, each draw
          fe.t = el("text", { class: "mt", x: 0, y: -5 }, gr);
        } else {
          gr.insertAdjacentHTML("beforeend", FIGSVG);
          // each figure has its own pace (about 56-75 s per loop) and starting point, both seeded by the agent id: stable across polls
          const dur = FIGP * (21 + (hash(f.aid) % 70) / 10) / 24, off = (hash(f.aid + "~") % 10000) / 10000 * dur;
          gr.style.setProperty("--dl2", `-${((hash(f.aid + "^") % 1000) / 1000 * CP).toFixed(2)}s`);
          fe.hop = gr.querySelector(".mhop");
          gr.style.setProperty("--dur", dur.toFixed(2) + "s"); gr.style.setProperty("--dl", `-${off.toFixed(2)}s`);
        }
        gr.style.transform = `translate(${f.x}px, ${f.y}px) scale(${f.sc || 1})`;
        gr.addEventListener("click", () => go(fe.nav));
        gr.addEventListener("keydown", (ev) => { if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); go(fe.nav); } });
        born(gr);
        figEls.set(f.k, fe);
      }
      fe.nav = f.nav;
      if (f.hl != null) { const h = fe.g.querySelector(":scope > .hit"); for (const [a, v] of [["x", -f.hl], ["width", f.hl + f.hr], ["y", -42], ["height", 42]]) h.setAttribute(a, v); }
      // card <-> job trip: the transform transition carries the figure, a little hop makes it an arc
      const where = f.home ? "card" : f.tk || "job";
      if (fe.where != null && fe.where !== where && fe.hop && fe.hop.animate && !matchMedia("(prefers-reduced-motion: reduce)").matches) {
        fe.hop.animate([{ transform: "translateY(0)" }, { transform: "translateY(-22px)", offset: 0.45 }, { transform: "translateY(0)" }], { duration: 700, easing: "ease-in-out" });
      }
      fe.where = where;
      if (!f.more) {
        fe.g.classList.toggle("incard", !!f.home);
        for (const t of ["idle", "done", "work", "compact", "think", "needs"]) fe.g.classList.toggle("st-" + t, f.st === t);
      }
      fe.g.style.transform = `translate(${f.x}px, ${f.y}px) scale(${f.sc || 1})`;
      if (f.color) fe.g.style.setProperty("--c", f.color);
      if (fe.t) fe.t.textContent = "+" + f.more;
      fe.title.textContent = f.title;
      fe.g.setAttribute("aria-label", f.title);
    }
    for (const [k, fe] of [...figEls]) if (!seenF.has(k)) drop(figEls, k, fe.g);
    svg.setAttribute("viewBox", `0 0 ${W} ${lay.H}`); svg.style.height = lay.H + "px";
    // keep looping animations in phase across re-renders (same idea as the page's syncAnims)
    try { for (const an of sec.getAnimations({ subtree: true })) if (an.effect && an.effect.getComputedTiming().iterations === Infinity) an.startTime = 0; } catch (e) { /* older browsers */ }
  }

  function clearAll() { gEdges.textContent = ""; gBands.textContent = ""; gBandsEst.textContent = ""; gNodes.textContent = ""; gCaps.textContent = ""; gFigs.textContent = ""; gOver.textContent = ""; panEls.clear(); nodeEls.clear(); edgeEls.clear(); capEls.clear(); figEls.clear(); lastSig = ""; }

  // ---------- next-hour strip: a separate little SVG under the map (not part of the node layout), left = now, right = now + 60 min
  const esc = (v) => String(v).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
  let endsSig = "";
  const endsRow = new Map();   // job id -> the label row it had last draw (labels stay put while they fit)
  let endsTallT = 0;           // when a label last needed the second row
  function drawEnds(ends, W) {
    if (!ends.length) { if (endsSig) { endsSig = ""; endsEl.textContent = ""; } endsEl.style.display = "none"; return; }
    const HOUR = 3600, CW = 6.2, X = (t) => Math.round(Math.max(3.5, Math.min(W - 3.5, t / HOUR * W)) * 10) / 10;
    const inside = ends.filter((e) => e.t < HOUR).sort((a, b) => a.t - b.t), later = ends.filter((e) => e.t >= HOUR).sort((a, b) => a.t - b.t);
    const tipOf = (e) => `${e.label} · done ~${clockAt(e.t)} (in ${span(e.t)})`;
    // jobs ending within 2% of the width of the first one in a group share one mark
    const marks = [];
    for (const e of inside) { const m = marks[marks.length - 1]; if (m && (e.t - m.t0) / HOUR * W < 0.02 * W) m.js.push(e); else marks.push({ t0: e.t, js: [e] }); }
    const items = marks.map((m) => { const names = [...new Set(m.js.map((e) => e.label))], n = m.js.length;
      return { x: X(m.js[0].t), id: m.js[0].id, color: m.js[0].color, tip: m.js.map(tipOf).join("\n"),
        text: n === 1 ? names[0] : names.length === 1 ? `${names[0]} ×${n}` : `${n} jobs` }; });
    // labels: row 0, else row 1 when they would collide, else none (the mark and its tooltip stay)
    const rowEnd = [-1e9, -1e9], lim = [W, W], lab = (cx, w, pref) => { const a = Math.max(0, Math.min(W - w, cx - w / 2));
      for (const r of pref === 1 ? [1, 0] : [0, 1]) if (a > rowEnd[r] + 4 && a + w < lim[r] - 4) { rowEnd[r] = a + w; return { r, a }; } return null; };
    let laterSvg = "";
    if (later.length) {   // reserved first, at the right end of row 0: the labels keep left of it
      const text = `+${later.length} later →`;
      lim[0] = W - text.length * CW;
      laterSvg = `<g><title>${esc(later.map(tipOf).join("\n"))}</title><text class="etk" x="${W}" y="28" text-anchor="end">${esc(text)}</text></g>`;
    }
    for (const it of items) it.l = lab(it.x, it.text.length * CW, endsRow.get(it.id));
    endsRow.clear();
    for (const it of items) if (it.l) endsRow.set(it.id, it.l.r);
    if (items.some((it) => it.l && it.l.r === 1)) endsTallT = Date.now();
    const H = Date.now() - endsTallT < 120000 ? 42 : 36;   // 36: room for the dots' 44 px hit areas (8 px of it in the gap above)
    let out = `<line class="ebase" x1="0" y1="14" x2="${W}" y2="14"/>`;
    for (let i = 0; i < 5; i++) {   // quarter ticks with clock times: now, +15, +30, +45, +60 min
      const x = i * W / 4;
      out += `<line class="ebase" x1="${x}" y1="14" x2="${x}" y2="18"/><text class="etk${i ? "" : " now"}" x="${x}" y="9" text-anchor="${i === 0 ? "start" : i === 4 ? "end" : "middle"}">${i ? "" : "now "}${esc(clockAt(i * 900))}</text>`;
    }
    items.forEach((it, i) => {   // hit area: 44 px tall, 22 px each side of the dot or up to the midpoint to the next dot
      it.h0 = i ? Math.max(it.x - 22, (items[i - 1].x + it.x) / 2) : it.x - 22; it.h1 = i < items.length - 1 ? Math.min(it.x + 22, (it.x + items[i + 1].x) / 2) : it.x + 22; });
    for (const it of items) {
      const hue = `color-mix(in srgb, ${esc(it.color)} 55%, var(--ink))`;   // as the card titles: the colour pulled toward the text colour so it reads in both themes
      out += `<g class="em" data-jid="${esc(it.id)}" tabindex="0" role="button"><title>${esc(it.tip)}</title><rect class="hit" x="${it.h0}" y="-8" width="${it.h1 - it.h0}" height="44"/><circle cx="${it.x}" cy="14" r="4" style="fill:${esc(it.color)};stroke:var(--panel)" stroke-width="1.5"/>` +
        (it.l ? `<text class="elb" x="${it.l.a}" y="${it.l.r ? 38 : 28}" style="fill:${hue}">${esc(it.text)}</text>` : "") + `</g>`;
    }
    out += laterSvg;
    const sig = `${W}|${H}|` + out;
    if (sig === endsSig) { endsEl.style.display = ""; return; }   // same picture: leave the DOM alone (no flicker)
    endsSig = sig;
    endsEl.setAttribute("viewBox", `0 0 ${W} ${H}`); endsEl.style.height = H + "px";
    endsEl.innerHTML = out; endsEl.style.display = "";
  }
  const endsHit = (ev) => ev.target.closest && ev.target.closest(".em");
  endsEl.addEventListener("click", (ev) => { const m = endsHit(ev); if (m) go({ t: "job", id: m.getAttribute("data-jid") }); });
  endsEl.addEventListener("keydown", (ev) => { const m = endsHit(ev); if (m && (ev.key === "Enter" || ev.key === " ")) { ev.preventDefault(); go({ t: "job", id: m.getAttribute("data-jid") }); } });

  // The looping animations run on the main thread, so they stand still while the Map tab is hidden, while the page is in the
  // background, while a sheet covers the Map (window.mapCover, called by the page), for map parts scrolled out of view, while a
  // finger drags (window.mapGesture), and for parts that cannot be seen: a figure shows one body view at a time (the stepped
  // opacity of its .vv groups) and one frame of a card figure (.cf), and card figures not in use are display: none. Paused
  // through the Web Animations API, not a CSS animation-play-state rule: toggling such a rule re-styles all ~2000 map elements
  // (120-250 ms on a 4x-throttled phone, a visible hitch at the start and end of every swipe); pause() / play() costs a few ms.
  // A resumed animation gets start time 0 again (what draw() pins), so every loop stays in phase with the others.
  const watched = new Set(), offEls = new Set();
  let gesture = false, covered = false, later = false, allPaused = false;   // allPaused: every animation is paused already
  const DNONE = ".mws .cv, .mws .turn", GATE_ANIM = /^mw[sc]-(v[A-Z]|fq\d|cf\d)/;
  const hid = new Map();   // part -> "d" (display: none) or "o" (opacity 0 right now): what its animations hide
  let gates = [], gTimer = 0;
  const resume = (a) => {
    try { if (a.effect.getComputedTiming().iterations === Infinity) { a.startTime = 0; return; } } catch (e) { /* play below */ }
    a.play();
  };
  // Is the animation's target inside a part that is not shown? (A part's own opacity animation keeps running: it brings the part back.)
  function inHidden(a) {
    const e = a.effect && a.effect.target, gate = GATE_ANIM.test(a.animationName);
    for (let n = e; n && n !== svg; n = n.parentNode) { const k = hid.get(n); if (k === "d" || (k === "o" && !(n === e && gate))) return true; }
    return false;
  }
  // When each body view and card frame is shown is known from its stepped opacity animation (all pinned to start time 0), so
  // it is worked out here, not read back from the page's styles each frame: gateKf[name] = the keyframe offsets and whether
  // the part is shown (opacity > 0) from each on.
  const gateKf = new Map(), LEAD = 30;   // a part's animations resume LEAD ms before it shows and pause LEAD ms after it hides
  function kfsOf(a) {
    let k = gateKf.get(a.animationName);
    if (!k) {
      const f = a.effect.getKeyframes().filter((x) => x.computedOffset < 1);   // progress never reaches 1
      k = { off: f.map((x) => x.computedOffset), on: f.map((x) => parseFloat(x.opacity) > 0) };
      gateKf.set(a.animationName, k);
    }
    return k;
  }
  // g.on: shown at time T; g.flip / g.next: when it next changes and to what; g.at: when to act on that.
  function gplan(g, T) {
    const k = g.k, n = k.off.length, p = ((((T - g.dl) % g.D) + g.D) % g.D) / g.D;
    let i = n - 1; while (i > 0 && k.off[i] > p) i--;
    g.on = k.on[i]; g.at = Infinity;
    for (let j = 0; j < 2 * n; j++) {
      const o = k.off[j % n] + (j >= n ? 1 : 0);
      if (o > p && k.on[j % n] !== g.on) { g.flip = T + (o - p) * g.D; g.next = !g.on; g.at = g.flip + (g.next ? -LEAD : LEAD); break; }
    }
  }
  function readGates(list) {
    hid.clear(); gates = [];
    const byEl = new Map();
    for (const e of svg.querySelectorAll(DNONE)) if (getComputedStyle(e).display === "none") hid.set(e, "d");
    const T = document.timeline.currentTime || performance.now();
    for (const a of list) {
      if (!("animationName" in a) || !GATE_ANIM.test(a.animationName)) continue;
      const e = a.effect.target, t = a.effect.getTiming();
      let under = false;
      for (let n = e; n && n !== svg; n = n.parentNode) if (hid.get(n) === "d") { under = true; break; }
      if (under || !(t.duration > 0)) continue;
      const g = { el: e, k: kfsOf(a), D: t.duration, dl: t.delay || 0, sub: null, used: false };
      gplan(g, T);
      if (!g.on) hid.set(e, "o");
      byEl.set(e, g);
    }
    // only a part that has animations of its own inside needs watching (a card frame holds none)
    for (const a of list) {
      if (!("animationName" in a)) continue;
      let n = a.effect && a.effect.target;
      if (n && GATE_ANIM.test(a.animationName)) n = n.parentNode;
      for (; n && n !== svg; n = n.parentNode) { const g = byEl.get(n); if (g) g.used = true; }
    }
    gates = [...byEl.values()].filter((g) => g.used);
  }
  // Is the animation's target inside a part scrolled out of view? Read from the one list of animations, not asked part by part:
  // each getAnimations call reads every animation of the page, so one per off-screen card cost ~100 ms per showing of the Map.
  function inOff(a) {
    if (!offEls.size) return false;
    for (let n = a.effect && a.effect.target; n && n !== svg; n = n.parentNode) if (offEls.has(n)) return true;
    return false;
  }
  function applyAnims(list, all) {
    // read every state first, then change: reading a CSS animation's playState after a pause() re-styles the page each time
    const pause = [], play = [];
    for (const a of list) {
      if (!("animationName" in a)) continue;   // CSS transitions (fade in / out) carry on
      const s = a.playState, want = all || inOff(a) || inHidden(a);
      if (want && s === "running") pause.push(a); else if (!want && s === "paused") play.push(a);
    }
    for (const a of pause) a.pause();
    for (const a of play) resume(a);
  }
  // At the next moment a part's view or frame changes: pause or resume the animations inside that part.
  function gateTick() {
    gTimer = 0;
    if (allPaused) return;
    try {
      const T = document.timeline.currentTime || performance.now(), flipped = [];
      for (const g of gates) {
        if (g.at > T + 2) continue;
        if (g.next) hid.delete(g.el); else hid.set(g.el, "o");
        flipped.push(g); gplan(g, g.flip + 1);
      }
      const list = new Set();
      for (const g of flipped) { if (!g.sub) g.sub = g.el.getAnimations({ subtree: true }).filter((a) => a.effect.target !== g.el); for (const a of g.sub) list.add(a); }
      if (list.size) applyAnims(list, false);
    } catch (e) { /* older browsers */ }
    armTick();
  }
  function armTick() {
    let at = Infinity;
    for (const g of gates) if (g.at < at) at = g.at;
    if (at < Infinity) gTimer = setTimeout(gateTick, Math.max(4, at - (document.timeline.currentTime || performance.now())));
  }
  function pauseAnims() {
    const all = gesture || covered || sec.hidden || document.hidden;
    if (all && allPaused) return;   // nothing to change (and no style flush of a parked map)
    allPaused = all;
    clearTimeout(gTimer); gTimer = 0;
    try {
      const list = svg.getAnimations({ subtree: true });
      if (!all) readGates(list);
      applyAnims(list, all);
    } catch (e) { /* older browsers: the animations keep running */ }
    if (!all) armTick();
  }
  document.addEventListener("visibilitychange", pauseAnims);
  // Drawing waits for the drag to end too (the page holds its own redraws the same way), so a swipe onto the Map shows the
  // picture it left and redraws once the finger is off.
  const refresh = () => { if (sec.hidden) return; if (gesture) { later = true; return; } schedule(); drawSess(); };
  window.mapGesture = (on) => {
    if (gesture === !!on) return;
    gesture = !!on; pauseAnims();
    if (!gesture && later) { later = false; refresh(); }
  };
  window.mapCover = (on) => { if (covered === !!on) return; covered = !!on; pauseAnims(); };   // a sheet is open over the Map (or closed again)
  // The page parks the hidden Map (#sec-map[hidden] in its CSS: content-visibility, not display: none), so its elements keep
  // their styles and layout and showing it again is cheap. Nothing is drawn while it is parked.
  // Shown again, a drawn Map's first frame is the parked picture as it stands (what a swipe shows, too); the redraw and the
  // animations follow it, so the frame is not held up by them. A Map not yet drawn is drawn before its first frame.
  let settling = false;
  new MutationObserver(() => {
    if (sec.hidden || !nodeEls.size) { settling = false; pauseAnims(); refresh(); return; }
    settling = true;
    requestAnimationFrame(() => setTimeout(() => { settling = false; pauseAnims(); refresh(); }, 0));
  }).observe(sec, { attributes: true, attributeFilter: ["hidden"] });
  const io = typeof IntersectionObserver === "function"
    ? new IntersectionObserver((es) => { for (const e of es) { if (e.isIntersecting) offEls.delete(e.target); else offEls.add(e.target); } pauseAnims(); }, { rootMargin: "120px 0px" }) : null;
  function watchAnims() {
    if (io) {
      for (const e of watched) if (!e.isConnected) { watched.delete(e); offEls.delete(e); io.unobserve(e); }
      for (const e of svg.querySelectorAll(".mn, .mws")) if (!watched.has(e)) { watched.add(e); io.observe(e); }
    }
    allPaused = false; pauseAnims();   // new parts, and draw() re-pinning start times, would otherwise run through a drag
  }

  // The font family and the writes below are redone only on change: a style read or DOM write on every poll restyles the running animations.
  let famStale = true, lastQuiet, lastAside;
  if (document.fonts && document.fonts.addEventListener) document.fonts.addEventListener("loadingdone", () => { famStale = true; });

  function update() {
    raf = 0;
    if (sec.hidden) return;   // parked on another tab: drawn when it shows (the mutation observer above)
    if (gesture) { later = true; return; }
    if (settling) return;   // just shown: refresh() draws after the first frame
    if (!snap || !snap.machine || !Array.isArray(snap.jobs)) return;
    if (famStale) try { const f = getComputedStyle(svg).fontFamily; if (f) { FAM = f; famStale = false; } } catch (e) { /* keep */ }
    const W = Math.floor(box.clientWidth - 4);   // the box has 2 px side padding (room for edge strokes)
    if (W < 120) return;  // tab hidden: draw when it is shown (the resize observer fires then)
    const g = build(snap, { phone: W < 720, slots: Math.max(3, Math.floor((W + 8) / (JOB_MIN_W + 8))) });
    if (W < 720) {  // phone: no Projects row; each agent / job keeps its project's hue and names it in its second line
      for (const e of g.edges) if (e.from.layer === 0 && e.to.layer === 3) e.to.sub = e.to.sub + " · " + e.from.label;   // agents keep their one-word state
      // lineage only for active things: an agent that is working or needs you, to its running helpers and jobs (bands always stay)
      // an agent that only waits is shown by its stick figure on the job, so it draws no line to the jobs it started
      const live = (n) => (n.cls === "working" && n.fig !== "wait") || n.cls === "needs";
      g.edges = g.edges.filter((e) => e.band || (e.from.layer === 1 && e.to.layer === 2) || (e.from.layer !== 0 && live(e.from) && e.to.cls === "working"));
      const keep = new Set(g.edges);
      g.nodes = g.nodes.filter((n) => n.layer !== 0);
      for (const n of g.nodes) { n.in = n.in.filter((e) => keep.has(e)); n.out = n.out.filter((e) => keep.has(e)); }
    }
    drawEnds(g.ends, W);
    const lay = layout(g, W, W < 720 ? 0 : wideGap.get(W) || 0);
    const mode = lay.vertical ? "v" : "h";
    if (mode !== curMode) { clearAll(); curMode = mode; }
    const sig = JSON.stringify([W, g.nodes.map((n) => [n.k, n.x, n.y, n.w, n.h, n.lines, n.t2s, n.t1y, n.t2y, n.cls, n.color, n.frac, n.segs, n.hrows && n.hrows.map((r) => [r.s, r.cls]), n.stk && [n.stk.pipXY, n.stk.panel]]), g.edges.map((e) => [e.k, e.d, e.w, e.op, e.flow]), lay.figs]);
    const quiet = g.nodes.every((n) => n.layer === 4);
    const aside = quiet ? "" : [g.busy.agents ? `${g.busy.agents} agent${g.busy.agents > 1 ? "s" : ""} active` : "", g.busy.jobs ? `${plural(g.busy.jobs, "job")} running` : ""].filter(Boolean).join(" · ");
    if (aside !== lastAside) { lastAside = aside; asideEl.textContent = aside; }
    if (quiet !== lastQuiet) { lastQuiet = quiet; emptyEl.hidden = !quiet; box.classList.toggle("quiet", quiet); }
    if (sig === lastSig) return;
    lastSig = sig;
    draw(g, lay, W);
    watchAnims();
  }
  const schedule = () => { if (!raf) raf = requestAnimationFrame(update); };

  // ---------- 4. tap a node: go to its card on the page
  const click = (t) => { const b = document.querySelector(`.tab[data-go="${t}"]:not([hidden])`); if (b) b.click(); return !!b; };
  // scroll to the target list, unfolding its Activity toggle first if it is folded; no outline flash (a box that
  // appears and fades with no stated reason read as a glitch)
  const reveal = (sel) => requestAnimationFrame(() => {
    const e = typeof sel === "string" ? document.querySelector(sel) : sel;
    if (!e) return;
    const tog = e.id && document.querySelector(`.acttog[data-act="${e.id}"][aria-expanded="false"]`);
    if (tog) tog.click();
    (tog || e).scrollIntoView({ block: "center", behavior: "smooth" });
  });
  function go(nav) {
    if (!nav) return;
    const sheet = (n) => { if (window.openSheet) window.openSheet(n); };   // the page's detail sheet over the map (index.html)
    const jump = (tab, sel) => { if (window.closeSheet) window.closeSheet(() => { click(tab); reveal(sel); }); else { click(tab); reveal(sel); } };
    if (nav.t === "expand") { if (ui.open.has(nav.id)) { ui.open.delete(nav.id); ui.open.delete(nav.id + "|all"); } else ui.open.add(nav.id); lastSig = ""; schedule(); }
    else if (nav.t === "now") sheet({ t: "jobs" });
    else if (nav.t === "agent" || nav.t === "job" || nav.t === "machine" || nav.t === "project") sheet(nav);
    else if (nav.t === "failed") jump("activity", "#recent");
    else if (nav.t === "outside") jump("activity", "#unm");
  }


  // ---------- 5. Sessions list: every session in one list, the one that ran most recently first (the page's "Sessions" button swaps
  // it for the job map). A session with no Claude link (the usage gauge's probes, finished one-off chats) sits in a fold at the bottom.
  const sessEl = document.getElementById("sess-map"), SESS_KEY = "map-sessions";
  let sessOn = false, sessHTML = "", sessQ = "", restOpen = false;   // sessQ: the search text, lower case; restOpen: the fold, kept across redraws
  const searchEl = document.getElementById("sess-search"), qEl = document.getElementById("sess-search-in"), qClr = document.getElementById("sess-search-clear");
  try { sessOn = localStorage.getItem(SESS_KEY) === "1"; } catch (e) { /* in-memory */ }
  const RANK = { needs: 0, working: 1, done: 2, idle: 3 };
  // What a row is ordered by, fixed while the list is open and its rank unchanged: a session that only refreshed a timestamp keeps
  // its place under the finger. Live ones by when they started, ended and idle ones by when they became so.
  const placed = new Map();   // session id -> {cls, t}
  const place = (g) => {
    let p = placed.get(g.a.id);
    if (!p || p.cls !== g.cls) placed.set(g.a.id, p = { cls: g.cls, t: (g.cls === "needs" || g.cls === "working" ? g.a.started : g.a.status_t) || 0 });
    return p.t;
  };

  function sessModel(st) {
    // the search: a session stays when its name, one of its projects (name or label) or its Now line (the summary) holds the text
    const hit = (a) => !sessQ || [a.name, a.project_label, a.summary, agState(a)[1], ...(a.home || []).flatMap((p) => [p.name, p.label])].some((t) => typeof t === "string" && t.toLowerCase().includes(sessQ));
    const ags = (st.agents || []).filter(hit).map((a) => {
      const [c, tx] = agState(a), idle = (c === "idle" && !window.localState(a)) || W.isOld(a);   // "Stopped" is said, not shown as an age
      return { a, cls: idle ? "idle" : c, tx, idle };
    });
    // working and waiting first, then the most recently idle
    ags.sort((x, y) => RANK[x.cls] - RANK[y.cls] || place(y) - place(x) || (x.a.id < y.a.id ? -1 : x.a.id > y.a.id ? 1 : 0));   // the latest first; ties by id
    const linked = (g) => g.a.entrypoint === "local-agent" || /^https:\/\//.test(g.a.open_url || "");
    return { list: ags.filter(linked), rest: ags.filter((g) => !linked(g)) };
  }

  const SPARK = `<svg viewBox="-12 -12 24 24" aria-hidden="true"><g stroke="#D97757" stroke-width="2.4" stroke-linecap="round">${SPARK_RAYS.map(([a, l]) => { const r = a * Math.PI / 180; return `<line x1="${(0.6 * Math.sin(r)).toFixed(2)}" y1="${(-0.6 * Math.cos(r)).toFixed(2)}" x2="${((l - 1.2) * Math.sin(r)).toFixed(2)}" y2="${(-(l - 1.2) * Math.cos(r)).toFixed(2)}"/>`; }).join("")}</g></svg>`;
  const coarse = (s) => s < 60 ? "<1 min" : s < 3600 ? `${Math.round(s / 60)} min` : s < 86400 ? `${Math.floor(s / 3600)} h` : `${Math.floor(s / 86400)} d`;
  // the row's state text in its parts: "Waiting on", the job's name (the one part that may be cut) and the age stay apart
  const stateHTML = (tx, age) => {
    const w = /^Waiting on (.*?)( \+\d+)?$/.exec(tx);
    return w ? `<span>Waiting on</span> <span class="sj">${esc(w[1])}</span> <span>${esc(`${(w[2] || "").trim()} · ${age}`.trim())}</span>`
      : `<span>${esc(tx)}</span> <span>· ${esc(age)}</span>`;
  };
  const rowHTML = (g) => {
    const a = g.a;
    const open = /^https:\/\//.test(a.open_url || "") ? `<a class="aopen" href="${esc(a.open_url)}" target="_blank" rel="noopener" aria-label="Open ${esc(a.name || "this session")} in Claude" title="Open in Claude"><span class="aoi">${SPARK}</span></a>` : window.canChat && a.entrypoint === "local-agent" ? `<button type="button" class="aopen lcgo" data-lc="${esc(a.id)}" aria-label="Open chat with ${esc(a.name || "this session")}" title="Open chat"><span class="aoi">${window.CHIP}</span></button>` : "";
    return `<div role="button" tabindex="0" class="sc ${g.cls}" data-id="${esc(a.id)}" style="--c:${W.agent(a)}"><i class="sd"></i><span class="sb"><span class="sn">${esc(a.name || "Session")}</span>${a.summary ? `<span class="ss">${esc(a.summary)}</span>` : ""}</span><span class="sg">${stateHTML(g.tx, coarse(a.status_since || 0))}</span>${open}</div>`;
  };

  function sessHtml(m) {
    if (!m.list.length && !m.rest.length) return `<div class="sm-none">${sessQ ? "No session matches" : "No sessions yet"}</div>`;
    const fold = restOpen || !!sessQ;   // a search shows its matches in the fold too
    let out = m.list.length ? `<div class="sl-list">${m.list.map(rowHTML).join("")}</div>` : "";
    if (m.rest.length) out += `<button type="button" class="sl-more" aria-expanded="${fold}">${fold ? "▾" : "▸"} ${m.rest.length} more without a Claude link</button>`
      + (fold ? `<div class="sl-list">${m.rest.map(rowHTML).join("")}</div>` : "");
    return out;
  }

  let sessApplied;   // the view last put in the DOM: rewritten only on a switch, as a write on every poll restyles the running animations
  function drawSess() {
    if (sessOn !== sessApplied) {
      sessApplied = sessOn;
      box.hidden = sessOn; keyEl.hidden = sessOn; sessEl.hidden = !sessOn; searchEl.hidden = !sessOn;
      sec.classList.toggle("sess-on", sessOn);   // the session list is for finding sessions: the cluster machines stay on the job map
    }
    if (!sessOn || !snap || !Array.isArray(snap.agents)) return;
    if (sec.hidden || !sessEl.getClientRects().length) return;   // on another tab: drawn when it shows (refresh above)
    const m = sessModel(snap), html = sessHtml(m);
    if (html !== sessHTML) {   // rebuilt only when what is drawn changes, so a poll that changes nothing costs nothing
      const f = document.activeElement && sessEl.contains(document.activeElement) ? document.activeElement.dataset.id : null;
      sessHTML = html; sessEl.innerHTML = html;
      if (f) { const e = [...sessEl.querySelectorAll(".sc")].find((x) => x.dataset.id === f); if (e) e.focus({ preventScroll: true }); }
    }
    const tips = new Map(m.list.concat(m.rest).map((g) => [g.a.id, `${g.a.name}\n${g.tx} · ${span(g.a.status_since)}${g.a.summary ? "\n" + g.a.summary : ""}`]));
    for (const e of sessEl.querySelectorAll(".sc")) { const t = tips.get(e.dataset.id) || ""; if (e.title !== t) e.title = t; }   // the age ticks on without a rebuild
  }
  sessEl.addEventListener("click", (ev) => { if (ev.target.closest(".sl-more") && !sessQ) { restOpen = !restOpen; sessHTML = ""; drawSess(); } });
;
  sessEl.addEventListener("click", (ev) => { const c = ev.target.closest(".sc"); if (c && !ev.target.closest(".aopen")) go({ t: "agent", id: c.dataset.id }); });
  sessEl.addEventListener("keydown", (ev) => { const c = ev.target.closest(".sc"); if (c && ev.target === c && (ev.key === "Enter" || ev.key === " ")) { ev.preventDefault(); go({ t: "agent", id: c.dataset.id }); } });
  const sessSearch = (v) => { qEl.value = v; sessQ = v.trim().toLowerCase(); qClr.hidden = !v; sessHTML = ""; drawSess(); };   // the field sits outside #sess-map: a poll's redraw leaves its text, focus and caret alone
  qEl.addEventListener("input", () => sessSearch(qEl.value));
  qClr.addEventListener("click", () => { sessSearch(""); qEl.focus(); });
  window.mapSessions = { on: () => sessOn, toggle: () => {
    sessOn = !sessOn; placed.clear(); try { localStorage.setItem(SESS_KEY, sessOn ? "1" : "0"); } catch (e) { /* ignore */ }
    sessHTML = ""; lastSig = ""; drawSess(); schedule(); return sessOn;
  } };

  // ---------- wiring
  // the page's "N idle" pill shows or hides the idle agents' cards; returns whether they are shown now
  window.mapToggleIdle = () => { const o = !ui.open.has("ag:older"); if (o) ui.open.add("ag:older"); else ui.open.delete("ag:older"); lastSig = ""; schedule(); return o; };
  window.mapIdleOpen = () => ui.open.has("ag:older");
  window.addEventListener("status", (ev) => { snap = ev.detail || snap; schedule(); drawSess(); });
  if (typeof ResizeObserver === "function") {
    new ResizeObserver(() => { const w = box.clientWidth; if (Math.abs(w - lastW) > 1) { lastW = w; schedule(); } }).observe(box);
    let sw = 0;
    new ResizeObserver(() => { const w = sessEl.clientWidth, was = sw; sw = w; if (w && !was) drawSess(); }).observe(sessEl);   // drawn when it first gets a width
  } else window.addEventListener("resize", () => schedule());
  schedule();
  drawSess();
})();

/* Your storage on the Map (plan/mockups/storage_30dec): how much of each disk is yours, others' and free, every bar in true
   proportion to its disk. This PC: a card under the gauges. The cluster: one bar per disk its machines share, drawn by the cluster part
   below (window.storeCluster). A tap opens the breakdown in the page's sheet. Figures: /api/storage (saved scans; a view starts none). */
(() => {
  "use strict";
  const sec = document.getElementById("sec-map"), box = document.getElementById("map-box"), body = document.getElementById("store-body");
  if (!sec || !box) return;
  if (!body) throw new Error("storage: #store-body (the storage sheet) is missing from the page");
  const esc = (s) => String(s == null ? "" : s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  const G = 2 ** 30, OLD_S = 2 * 86400;
  // 310 GB, 4.9 TB, 400 MB; `bare` leaves out GB, as beside a bar whose first figure names it; `tb` counts in TB from 100 GB, as on a
  // disk of a TB or more (free 0.4 TB of 4.9 TB)
  const size = (b, bare, tb) => b >= (tb ? 100 : 1000) * G ? `${(b / 1024 / G).toFixed(1)} TB` : b >= 100 * G ? `${Math.round(b / G)}${bare ? "" : " GB"}` : b >= G ? `${(b / G).toFixed(b >= 10 * G && bare ? 0 : 1).replace(/\.0$/, "")}${bare ? "" : " GB"}` : `${Math.round(b / 2 ** 20)} MB`;
  const ago = (s) => s < 3600 ? `${Math.max(1, Math.round(s / 60))} min` : s < 2 * 86400 ? `${Math.round(s / 3600)} h` : `${Math.round(s / 86400)} d`;
  const old = (at) => Date.now() / 1000 - at > OLD_S;
  const aged = (at, word) => `${word || "measured"} ${ago(Date.now() / 1000 - at)} ago${old(at) ? " · out of date" : ""}`;
  const partly = (n) => `partial, ${n} folders not readable`;
  // on the Map a figure carries words only when it is not a current, whole one; the sheet gives every reading's age
  const flags = (at, partial) => [at != null && old(at) ? aged(at) : "", partial ? partly(partial) : ""].filter(Boolean).join(" · ");

  let doc = null, err = null, sig = "", dsig = "";
  // one disk as {total, free, yours|null, why}: `why` says why there is no figure of yours
  const pcDisk = (p) => ({ total: p.total, free: p.free, yours: p.yours, why: p.why });
  const clDisk = (d) => {
    const y = d.yours && d.yours.bytes, over = y != null && y > d.total - d.free;
    return { total: d.total, free: d.free, yours: over || y == null ? null : y, why: over ? "the last scan is larger than what the disk now holds" : d.note ? "not read" : "not measured yet" };
  };
  // the three parts of a bar, as shares of the whole disk: yours from the left, then others' (or all that is used), the rest free
  const shares = (d) => { const used = d.total - d.free; return { yours: (d.yours || 0) / d.total, oth: (used - (d.yours || 0)) / d.total }; };
  const hbar = (d, tall) => {
    const s = shares(d);
    return `<span class="st-bar${tall ? " tall" : ""}"><i class="st-you" style="width:${(100 * s.yours).toFixed(3)}%"></i><i class="st-oth" style="width:${(100 * s.oth).toFixed(3)}%"></i></span>`;
  };
  const words = (d, long) => {
    const tb = d.total >= 1000 * G;
    return d.yours == null
      ? `<span class="st-l"><span class="st-no">yours: ${esc(d.why)}</span><span>free ${size(d.free, false, tb)}</span></span>`
      : `<span class="st-l${long ? " long" : ""}"><b class="st-y">yours ${size(d.yours)}</b><span>${long ? "others" : "other"} ${size(d.total - d.free - d.yours, !long, tb)}</span><span>free ${size(d.free, !long, tb)}</span></span>`;
  };
  // a drive that is there and cannot be read: a dashed box with the cause, in the place of its bar
  const gone = (u) => `<div class="st-gone-pc"><b>Disk ${esc(u.name)}</b> not read: ${esc(u.why)}</div>`;
  const ICON = `<svg viewBox="0 0 22 18" aria-hidden="true"><rect x="1" y="2" width="20" height="14" rx="3"/><path d="M1 10h20"/><circle cx="16" cy="13" r="1"/></svg>`;

  // ---------- this PC: the card under the gauges
  const card = document.createElement("div");
  card.id = "st-pc";
  document.getElementById("map-svg").insertAdjacentElement("afterend", card);
  const pcName = (p) => p.name === "/" ? "This PC's disk" : `Disk ${p.name}`;
  function drawCard() {
    let html = "";
    if (err) html = `<div class="st-fail">your storage: not read (${esc(err)})</div>`;
    else if (doc && doc.pc) {
      const p = doc.pc;
      const f = flags(p.at, p.partial);
      html = `<div class="st-card" role="button" tabindex="0" data-disk="pc" aria-label="${esc(pcName(p))}: your storage"><span class="st-h">${ICON}<b>${esc(pcName(p))}</b><span>${size(p.total)}</span></span>${hbar(pcDisk(p))}${words(pcDisk(p))}${f ? `<span class="st-age">${esc(f)}</span>` : ""}</div>${p.unreadable.map(gone).join("")}`;
    }
    if (html !== sig) { sig = html; card.innerHTML = html; }
  }

  // ---------- the cluster: rows of an SVG 390 wide, drawn by the cluster part
  const T = (x, y, s, fs, cls, anchor) => `<text x="${x}" y="${y}" font-size="${fs}" class="${cls}"${anchor ? ` text-anchor="${anchor}"` : ""}>${s}</text>`;
  const X0 = 78, X1 = 382, BW = X1 - X0;
  // a cause in lines of the bar's width; past two it ends in "…" and the sheet has it whole
  const lines = (s) => { const out = String(s).match(/.{1,52}(\s|$)|.{1,52}/g).map((x) => x.trim()); if (out.length > 2) out[1] = out[1].slice(0, 51) + "…"; return out.slice(0, 2); };
  window.storeCluster = (y0) => {
    const c = doc && doc.cluster;
    if (!c) return { h: 0, html: "" };
    const disks = Object.entries(c.disks), down = Object.entries(c.machines).filter(([, m]) => m.error);
    let y = y0, out = "";
    const cut = (t) => t.length > 9 ? t.slice(0, 8) + "…" : t;
    // no bar: a dashed one that says so, with the cause under it
    const dashed = (head, text, why) => {
      const ls = why ? lines(why) : [];
      let g = `<g class="st-gone" role="button" tabindex="0" data-disk="unread" aria-label="${esc(`${head}: ${text}${why ? ": " + why : ""}`)}"><rect class="hit" x="4" y="${y - 4}" width="382" height="${24 + 12 * ls.length}"/>`;
      g += T(12, y + 11, esc(cut(head)), 11.5, "cl-t st-b") + `<rect class="st-unread" x="${X0}" y="${y}" width="${BW}" height="14" rx="7"/>` + T(X0 + BW / 2, y + 11, esc(text), 10, "cl-m", "middle");
      ls.forEach((l, i) => { g += T(X0, y + 27 + 12 * i, esc(l), 10, "cl-m"); });
      out += g + "</g>";
      y += 24 + 12 * ls.length;
    };
    disks.forEach(([id, d], i) => {
      const k = clDisk(d), s = shares(k), w = (f) => (BW * f).toFixed(2), clip = `st-clip${i}`;
      let g = `<g class="st-row" role="button" tabindex="0" data-disk="${esc(id)}" aria-label="${esc(d.label)}: your storage">`;
      g += `<rect class="hit" x="4" y="${y - 6}" width="382" height="48"/><g class="st-ic" transform="translate(12 ${y - 2}) scale(.9)"><rect x="1" y="2" width="20" height="14" rx="3"/><path d="M1 10h20"/><circle cx="16" cy="13" r="1"/></g>`;
      g += T(36, y + 11, esc(d.label.length > 7 ? d.label.slice(0, 6) + "…" : d.label), 11.5, "cl-t st-b");
      g += `<clipPath id="${clip}"><rect x="${X0}" y="${y}" width="${BW}" height="12" rx="6"/></clipPath><g clip-path="url(#${clip})"><rect class="st-trk" x="${X0}" y="${y}" width="${BW}" height="12"/><rect class="st-oth" x="${(X0 + BW * s.yours).toFixed(2)}" y="${y}" width="${w(s.oth)}" height="12"/><rect class="st-you" x="${X0}" y="${y}" width="${w(s.yours)}" height="12"/></g>`;
      g += k.yours == null ? T(X0, y + 27, esc(`yours: ${k.why}`), 11, "cl-m") + T(X1, y + 27, `free ${size(k.free, false, k.total >= 1000 * G)}`, 11, "cl-m", "end")
        : T(X0, y + 27, `yours ${size(k.yours)}`, 11, "st-yt st-b") + T(X0 + BW * 0.5, y + 27, `others ${size(k.total - k.free - k.yours, false, k.total >= 1000 * G)}`, 11, "cl-m", "middle") + T(X1, y + 27, `free ${size(k.free, false, k.total >= 1000 * G)}`, 11, "cl-m", "end");
      // the disk's own figures are old, yours are old or partial, or the last reading failed: said under the bar, with the cause
      const errs = d.members.map((n) => c.machines[n] && c.machines[n].error);
      const failed = errs.every(Boolean) ? `not read now: ${errs[0]}` : d.note ? `${d.yours ? "last scan failed: " : ""}${d.note}` : "";
      const f = d.yours ? flags(d.yours.at, d.yours.unreadable) : "";
      const under = [f || (old(d.read) ? aged(d.read, "disk read") : ""), ...(failed ? lines(failed) : [])].filter(Boolean);
      under.forEach((l, n) => { g += T(X1, y + 40 + 12 * n, esc(l), 10, "cl-m", "end"); });
      const hit = 36 + 12 * under.length;
      out += g.replace('height="48"', `height="${hit + 6}"`) + "</g>";
      y += hit + 8;
    });
    // machines that have never given a disk
    const never = down.filter(([, m]) => !c.disks[m.disk]);
    if (c.error) dashed("home", "not read: the machine list is refused", c.error);
    else if (!disks.length && never.length && never.every(([, m]) => m.error.startsWith("not reachable"))) dashed("home", "not read: cluster not reachable", never[0][1].error.replace(/^not reachable: /, ""));
    else if (never.length) for (const [name, m] of never) dashed(name, "not read", m.error);
    else if (!disks.length && doc.machines_listed) dashed("home", "not measured yet");
    return { h: y - y0, html: out };
  };

  // ---------- the sheet
  const rows = (parts, whole) => parts.map((p) => `<div class="st-row2"><span class="st-n">${esc(p.label)}</span>${p.why ? `<span class="st-why">not read: ${esc(p.why)}</span>` : `<span class="st-pb">${p.bytes == null ? "" : `<i style="width:${Math.min(100, 100 * p.bytes / whole).toFixed(3)}%"></i>`}</span><b>${p.bytes == null ? "< 256 MB" : size(p.bytes)}</b>`}</div>`).join("");
  const head = (t, as) => `<h3 class="st-cap">${esc(t)}${as ? ` <span>${esc(as)}</span>` : ""}</h3>`;   // `as`: a path, kept in its own case
  const note = (t) => `<div class="st-age">${esc(t)}</div>`;
  function sheetHtml(id) {
    if (!doc) return { title: "Your storage", html: note(err ? `not read: ${err}` : "reading…") };
    if (id === "unread") {
      const c = doc.cluster, errs = Object.entries(c.machines).filter(([, m]) => m.error);
      return { title: "Your storage · not read", html: (c.error ? note(c.error) : "") + errs.map(([name, m]) => note(`${name}: ${m.error}`)).join("") || note("every machine answers now") };
    }
    if (id === "pc") {
      const p = doc.pc, d = pcDisk(p);
      let h = `<div class="st-top"><span>${esc(pcName(p))}</span><span>${size(p.total)}</span></div>${hbar(d, true)}${words(d)}`;
      const whole = p.yours || Math.max(1, ...p.parts.map((x) => x.bytes));
      if (p.parts.length) h += head(p.name === "/" ? "Yours" : `Yours on ${p.name}`) + rows(p.parts, whole);
      if (p.folders.length) h += head("The workstation's folders", p.folders.every((x) => x.label.startsWith("~/")) ? "(in Linux home)" : "") + rows(p.folders, whole);
      for (const v of p.others) {
        const o = { total: v.total, free: v.free };
        h += `<div class="st-top gap"><span>Disk ${esc(v.name)}</span><span>${size(v.total)}</span></div><span class="st-bar tall"><i class="st-oth" style="width:${(100 * (1 - o.free / o.total)).toFixed(3)}%"></i></span><span class="st-l"><span>used ${size(v.total - v.free)}, owner not split</span><span>free ${size(v.free, true)}</span></span>`;
      }
      h += p.unreadable.map(gone).join("");
      if (p.partial) h += note(`Partial: ${p.partial} folders could not be read, so yours is more than shown`);
      h += note(p.at != null ? `Scanned ${new Date(p.at * 1000).toLocaleDateString("en-GB", { day: "numeric", month: "short" })}${old(p.at) ? " · out of date" : ""}, by the existing 6-hourly scans` : "No scan yet; the 6-hourly scans make one");
      return { title: "This PC · your storage", html: h };
    }
    const d = doc.cluster.disks[id];
    if (!d) return { title: "Your storage", html: note("this disk is no longer in the machine list") };
    const k = clDisk(d), n = d.members.length;
    let h = `<div class="st-top"><span>${esc(d.label)}: ${n > 1 ? `homes, same disk on all ${["two", "three", "four", "five", "six"][n - 2] || n}` : `home on ${esc(d.members[0])}`}</span><span>${size(d.total)}</span></div>${hbar(k, true)}${words(k, true)}`;
    h += note([n > 1 ? d.members.join(", ") : "", aged(d.read, "disk read"), d.yours ? `yours ${aged(d.yours.at)} by ${d.scanned_by}` : ""].filter(Boolean).join(" · "));
    if (d.yours && d.yours.unreadable) h += note(`Partial: ${d.yours.unreadable} folders could not be read, so yours is more than shown`);
    if (d.note) h += note(`Last scan${d.tried ? " " + aged(d.tried, "started") : ""} gave no figure: ${d.note}`);
    const whole = d.yours ? Math.max(1, d.yours.bytes) : 1;
    const ours = d.folders.filter((p) => p.label !== "rest of your files"), rest = d.folders.filter((p) => p.label === "rest of your files");
    if (ours.length) h += head("The workstation's folders", d.root) + rows(ours, whole) + head("Outside those folders") + rows(rest, whole);
    else if (d.yours) h += note("The workstation's folder is not in your home there, so yours is not split");
    for (const [name, m] of Object.entries(doc.cluster.machines)) if (m.error && m.disk === id) h += note(`${name}: ${m.error}`);
    return { title: `${d.label} · your storage`, html: h };
  }
  window.storeSheetDraw = () => {
    const sh = window.sheetSel && window.sheetSel();
    if (!sh || sh.k !== "storage") { dsig = ""; return; }
    const r = sheetHtml(sh.disk), key = sh.disk + r.html;
    document.getElementById("sh-title").textContent = r.title;
    if (key === dsig) return;   // redrawn only when it changed, and the sheet keeps its scroll
    const sb = document.getElementById("sh-body"), y = sb.scrollTop;
    dsig = key; body.innerHTML = r.html; sb.scrollTop = y;
  };

  const open = (id) => window.openSheet({ t: "storage", disk: id });
  const tap = (ev) => { const t = ev.target.closest && ev.target.closest("[data-disk]"); if (t) open(t.getAttribute("data-disk")); };
  const key = (ev) => { if ((ev.key === "Enter" || ev.key === " ") && ev.target.matches && ev.target.matches("[data-disk]")) { ev.preventDefault(); open(ev.target.getAttribute("data-disk")); } };
  sec.addEventListener("click", tap);
  sec.addEventListener("keydown", key);

  const css = document.createElement("style");
  css.textContent = `
  #st-pc { max-width: 480px; margin: 6px auto 0; }
  .st-card { display: block; cursor: pointer; background: var(--panel); border: 2px solid var(--line); border-radius: 12px; padding: 8px 12px; }
  .st-card:focus-visible, #cl-map .st-row:focus-visible .hit { outline: 2px solid var(--accent); stroke: var(--accent); }
  .st-h { display: flex; align-items: center; gap: 6px; font-size: 13.5px; } .st-h > span { margin-left: auto; color: var(--muted); font-size: 11.5px; }
  .st-h svg { width: 18px; } .st-h svg, .st-ic { fill: none; stroke: var(--muted); stroke-width: 1.5; }
  .st-bar { display: flex; height: 12px; border-radius: 6px; overflow: hidden; margin: 6px 0 4px; background: color-mix(in srgb, var(--ink) 12%, var(--panel)); }
  .st-bar.tall { height: 22px; border-radius: 11px; }
  .st-bar i { display: block; height: 100%; flex: none; }
  .st-bar .st-you, .st-pb i { background: var(--accent); } .st-bar .st-oth { background: color-mix(in srgb, var(--ink) 38%, var(--panel)); }
  .st-l { display: flex; gap: 16px; justify-content: flex-end; font-size: 11.5px; color: var(--muted); }
  .st-l > :first-child { margin-right: auto; } .st-l.long { justify-content: space-between; } .st-l.long > :first-child { margin-right: 0; }
  .st-y, .st-yt { color: var(--accent); fill: var(--accent); } .st-b { font-weight: 700; }
  .st-age { display: block; font-size: 10.5px; color: var(--faint); text-align: right; margin-top: 2px; }
  .st-fail { font-size: 11px; color: var(--muted); text-align: center; }
  .st-gone-pc { border: 1.5px dashed var(--faint); border-radius: 10px; padding: 6px 12px; margin-top: 6px; font-size: 11.5px; color: var(--muted); overflow-wrap: anywhere; }
  .st-why { grid-column: 2 / 4; border: 1.5px dashed var(--faint); border-radius: 6px; padding: 2px 8px; color: var(--muted); overflow-wrap: anywhere; }
  #cl-map .st-row, #cl-map .st-gone { cursor: pointer; outline: none; }
  #cl-map .st-gone:focus-visible .hit { stroke: var(--accent); }
  .st-trk { fill: color-mix(in srgb, var(--ink) 12%, var(--panel)); } .st-row .st-oth { fill: color-mix(in srgb, var(--ink) 38%, var(--panel)); } .st-row .st-you { fill: var(--accent); }
  .st-unread { fill: none; stroke: var(--faint); stroke-width: 1.5; stroke-dasharray: 4 4; }
  #store-body { padding: 2px 4px 8px; font-size: 12px; }
  #store-body .st-age { text-align: left; margin-top: 6px; }
  .st-top { display: flex; justify-content: space-between; gap: 8px; font-weight: 600; } .st-top > span:last-child { color: var(--muted); font-weight: 400; white-space: nowrap; } .st-top.gap { margin-top: 18px; }
  .st-cap { margin: 18px 0 6px; font-size: 11.5px; letter-spacing: .08em; text-transform: uppercase; color: var(--faint); overflow-wrap: anywhere; } .st-cap span { text-transform: none; }
  .st-row2 { display: grid; grid-template-columns: 38% 1fr 5.8em; align-items: center; gap: 8px; min-height: 30px; }
  .st-n { overflow-wrap: anywhere; } .st-row2 b { text-align: right; white-space: nowrap; }
  .st-pb i { display: block; height: 10px; min-width: 2px; border-radius: 2px; }`;
  document.head.appendChild(css);

  async function load() {
    try {
      const r = await fetch("/api/storage", { cache: "no-store" });
      if (!r.ok) throw new Error(`HTTP ${r.status}: ${(await r.text()).slice(0, 120)}`);
      const d = await r.json();
      if (!d.cluster || !d.cluster.disks) throw new Error("the answer has no cluster block");
      doc = d; err = null;
    } catch (e) { err = e.message; console.error("storage", e); }
    drawCard(); window.storeSheetDraw();
    window.dispatchEvent(new CustomEvent("storage-doc"));
    return !err;
  }
  const feed = window.sideFeed("storage_ver", 3600, () => !sec.hidden, load);
  setInterval(() => { feed.tick(); }, 30000);
  window.addEventListener("status", () => { drawCard(); window.storeSheetDraw(); });   // the ages move
})();

/* Cluster machines on the Map (spec machines_map_build, concept G): under the PC scene, one column per cluster node. Its jobs are the
   ones whose command is `ssh <node> ...` (the server tags them j.node, and waiting ones j.node_place = 1 for the next to start);
   its hardware and other people's use come from /api/cluster/nodes (tools/cluster_status.py, one sample every 2 s while the Map is open).
   A tap on a column opens that machine's page. Nothing here is invented: no answer from the nodes shows one muted line. */
(() => {
  "use strict";
  const sec = document.getElementById("sec-map"), W = window.wsColors;
  if (!sec || !W) return;
  let NODES = [], LABEL = "CLUSTER";   // set from the answer of /api/cluster/nodes (the config keys cluster_nodes, cluster_label)
  const GB = 2 ** 30, SHOW = 3, POLL_MS = 2000, STALE_S = 30;
  const esc = (s) => String(s == null ? "" : s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  const cut = (s, n) => { s = String(s); return s.length > n ? s.slice(0, Math.max(1, n - 1)).trimEnd() + "…" : s; };
  const nice = (n) => String(n || "job").replace(/\.(py|sh|jl|R|m|js|ipynb)\b/g, "").replace(/[\s_-]+/g, " ").trim() || "job";
  const hm = (ms) => new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hour12: false });
  const spanC = (s) => { const m = Math.round(s / 60); return m < 1 ? "<1m" : m < 60 ? `${m}m` : `${Math.floor(m / 60)}h${m % 60 ? String(m % 60).padStart(2, "0") + "m" : ""}`; };
  const etaS = (s) => { let t = 0, ok = false; String(s || "").replace(/(\d+(?:\.\d+)?)\s*(d|h|m|s)/gi, (m, v, u) => { ok = true; t += parseFloat(v) * { d: 86400, h: 3600, m: 60, s: 1 }[u.toLowerCase()]; }); return ok ? t : null; };
  const leftOf = (j) => { if (j.progress && j.progress.left != null) return j.progress.left; const e = etaS(j.eta); return e != null && j.elapsed != null ? Math.max(0, e - j.elapsed) : null; };
  const colOf = (j) => { const a = W.agentOf(j); return a ? W.project(W.projectOf(a)) : W.project(j.project); };   // the job's project colour

  const css = document.createElement("style");
  css.textContent = `
  #cl-map { margin: 4px auto 0; width: 100%; max-width: 480px; }   /* drawn 390 wide for a phone: on a wide page it stays near that size, so its text matches the map's */
  #cl-map svg, #cl-detail svg { display: block; width: 100%; font-family: var(--f-body); overflow: visible; }
  #cl-map .cln, #cl-detail .cln { cursor: pointer; outline: none; }
  #cl-map .cln:focus-visible .hit { stroke: var(--accent); stroke-width: 2; }
  #cl-map .hit, #cl-detail .hit { fill: transparent; stroke: none; }
  #cl-map .cl-job, #cl-detail .cl-job { cursor: pointer; outline: none; }
  #cl-map .cl-job:focus-visible > rect:first-child, #cl-detail .cl-job:focus-visible > rect:first-child { stroke: var(--accent); stroke-width: 2; }
  .cl-t { fill: var(--ink); } .cl-m { fill: var(--muted); } .cl-cap { fill: var(--faint); letter-spacing: .09em; }
  .cl-card { fill: var(--panel); stroke: var(--line); stroke-width: 2; }
  .cl-wait { fill: color-mix(in srgb, var(--ink) 3%, var(--panel)); stroke: var(--faint); stroke-width: 2; stroke-dasharray: 5 4; }
  .cl-trk { fill: color-mix(in srgb, var(--ink) 12%, var(--panel)); }
  .cl-oth { fill: color-mix(in srgb, var(--ink) 38%, var(--panel)); }
  .cl-gcard { stroke: color-mix(in srgb, var(--ink) 38%, var(--panel)); }
  .cl-fig { stroke: color-mix(in srgb, var(--ink) 38%, var(--panel)); stroke-width: 2.2; stroke-linecap: round; fill: none; }
  .cl-fig circle { fill: var(--bg, var(--panel)); }
  .cl-rib { fill: none; opacity: .38; }
  .cl-line { stroke: var(--line); stroke-width: 2; fill: none; } .cl-vpn { stroke: var(--faint); stroke-width: 2; stroke-dasharray: 2 4; stroke-linecap: round; }
  .cl-off { text-align: center; color: var(--muted); font-size: 11px; padding: 10px 0 2px; }
  .cl-vpnt { font-weight: 700; } #cl-map g.cl-vpnt[aria-expanded] { cursor: pointer; outline: none; } #cl-map g.cl-vpnt:focus-visible .hit { stroke: var(--accent); stroke-width: 2; }
  .cl-off button.cl-vpnt { font: inherit; font-weight: 700; color: inherit; background: none; border: 0; padding: 8px 4px; margin: -8px -4px; cursor: pointer; }
  #cl-map .cl-vpn.warn { stroke: var(--queue); } #cl-map g.cl-vpnt.warn > text { fill: var(--queue); } #cl-map .cl-off .cl-vpnt.warn { color: var(--queue); }
  #node-body { padding: 2px 2px 0; }`;
  document.head.appendChild(css);
  const host = document.createElement("div"), det = document.getElementById("node-body");   // det: the machine page, in the bottom sheet (index.html)
  if (!det) throw new Error("cluster Map: #node-body (the machine sheet) is missing from the page");
  host.id = "cl-map";
  const after = document.getElementById("map-box");
  if (after) after.insertAdjacentElement("afterend", host); else sec.appendChild(host);

  // ---------- data
  let snap = window.__lastStatus || null, doc = null, fetchErr = false, sig = "", dsig = "";
  const jobsOf = (st) => {
    const out = {};
    for (const n of NODES) out[n] = { run: [], queue: [] };
    for (const j of (st && st.jobs) || []) {
      if (!j.node || !out[j.node]) continue;
      const L = window.JOB_LANES;
      if (L.running.includes(j.state) || L.paused.includes(j.state)) out[j.node].run.push(j);
      else if (L.queued.includes(j.state)) out[j.node].queue.push(j);
    }
    for (const n of NODES) { out[n].run.sort((a, b) => (a.started || 0) - (b.started || 0)); out[n].queue.sort((a, b) => (a.node_place || 1e9) - (b.node_place || 1e9)); }
    return out;
  };
  // when each job on a node should end: a running job by its progress or --eta; a waiting one after the running jobs and those before it
  const etas = (nd) => {
    const res = new Map();
    let t = 0, known = true;
    for (const j of nd.run) { const l = leftOf(j); if (l == null) known = false; else t = Math.max(t, l); res.set(j.id, l); }
    for (const j of nd.queue) {
      const e = etaS(j.eta);
      if (!known || e == null) { known = false; res.set(j.id, null); } else { t += e; res.set(j.id, t); }
    }
    return res;
  };
  const namer = (st, js) => (window.mapJobNamer ? window.mapJobNamer(st, js) : (j) => j.label || nice(j.name));
  // for the Map's next-hour strip (map.js build): every cluster job that has a finish time
  window.clusterEnds = (st) => {
    const by = jobsOf(st), all = NODES.flatMap((n) => by[n].run.concat(by[n].queue)), nm = namer(st, all), out = [];
    for (const n of NODES) for (const [id, t] of etas(by[n])) {
      const j = all.find((x) => x.id === id);
      if (t != null && j) out.push({ id, label: nm(j), color: colOf(j), t });
    }
    return out;
  };

  // who else is on a node, from what it reports: [{ name, cpu threads, gpu: [[gpu name, GB]], mem GB }], most use first
  function others(d) {
    const known = new Set(d.users || []);
    for (const g of d.gpus) for (const [u] of g.who) known.add(u);
    const full = (u) => { if (!u.endsWith("+")) return u; const m = [...known].filter((k) => k.startsWith(u.slice(0, -1))); return m.length === 1 ? m[0] : u.slice(0, -1) + "…"; };
    const by = new Map(), get = (u) => { if (!by.has(u)) by.set(u, { name: u, cpu: 0, gpu: [], mem: 0 }); return by.get(u); };
    for (const [u, pct] of d.cpu_users || []) if (full(u) !== "you") get(full(u)).cpu += pct / 100;
    for (const g of d.gpus) for (const [u, mib] of g.who) if (u !== "you") get(u).gpu.push([g.name + (d.gpus.length > 1 ? " #" + g.i : ""), mib / 1024]);
    for (const [u, b] of d.mem_users || []) if (full(u) !== "you") get(full(u)).mem += b / GB;
    return [...by.values()].filter((x) => x.gpu.length || x.cpu >= 0.5 || x.mem >= 2)
      .sort((a, b) => (b.gpu.reduce((s, g) => s + g[1], 0) * 4 + b.cpu) - (a.gpu.reduce((s, g) => s + g[1], 0) * 4 + a.cpu));
  }
  const mine = (list, who) => (list || []).filter(([u]) => u === who).reduce((s, [, v]) => s + v, 0);
  // the node's parts, each { kind, cap, ours, oth, name, model, text } in its own unit (threads or GB)
  function parts(d) {
    const cpuUsers = d.cpu_users || [], oursCpu = Math.min(d.load, mine(cpuUsers, "you") / 100);
    const used = (d.mem_total - d.mem_free) / GB, oursMem = Math.min(used, mine(d.mem_users, "you") / GB);
    const out = [{ kind: "cpu", name: "CPU", model: d.cpu_model, cap: d.threads, ours: oursCpu, oth: Math.max(0, d.load - oursCpu), text: `${Math.round(d.load)}/${d.threads} threads` }];
    for (const g of d.gpus) {
      const total = g.total / 1024, usedG = g.used / 1024, o = Math.min(usedG, mine(g.who, "you") / 1024);
      out.push({ kind: "gpu", name: "GPU" + (d.gpus.length > 1 ? " " + g.i : ""), model: g.name, cap: total, ours: o, oth: Math.max(0, usedG - o), util: g.util,
        text: `${usedG.toFixed(1)}/${total.toFixed(0)} GB · ${g.util}%` });
    }
    out.push({ kind: "ram", name: "Memory", model: "", cap: d.mem_total / GB, ours: oursMem, oth: Math.max(0, used - oursMem), text: `${used.toFixed(0)}/${(d.mem_total / GB).toFixed(0)} GB` });
    return out;
  }

  // ---------- pictures
  const T = (x, y, txt, size, w, cls, anchor) => `<text x="${x.toFixed(1)}" y="${y.toFixed(1)}" font-size="${size}" font-weight="${w}" class="${cls}"${anchor ? ` text-anchor="${anchor}"` : ""}>${txt}</text>`;
  const fig = (x, y) => `<g class="cl-fig"><circle cx="${x}" cy="${y}" r="4.2"/><path d="M${x},${y + 4} v9 M${x - 5},${y + 8} h10 M${x},${y + 13} l-4,7 M${x},${y + 13} l4,7"/></g>`;
  const rib = (x1, y1, x2, y2, w, col) => { const my = (y1 + y2) / 2; return `<path class="cl-rib" d="M${x1},${y1} C${x1},${my} ${x2},${my} ${x2},${y2}" stroke="${col}" stroke-width="${w.toFixed(1)}"/>`; };
  // The node icons are the Map's own machine-card icons (the .mini .mlabel svg.part drawings in index.html), one definition: the markup is
  // read from there, ids made unique per use (a tag), and drawn as a nested svg of the given size.
  const PART_LABEL = { cpu: "CPU", ram: "Memory", gpu: "GPU" }, partSrc = {};
  const ICON = (kind, x, y, sz, tag) => {
    if (!partSrc[kind]) {
      const lab = PART_LABEL[kind], src = [...document.querySelectorAll(".mini .mlabel svg.part")].find((v) => v.parentElement.textContent.trim().startsWith(lab));
      if (!src) throw new Error(`cluster node icon: no ${lab} icon (.mini .mlabel svg.part) in the page`);
      partSrc[kind] = src.innerHTML;
    }
    const m = partSrc[kind], ids = [...m.matchAll(/\bid="([^"]+)"/g)].map((r) => r[1]);
    let u = m;
    for (const id of ids) u = u.split(`id="${id}"`).join(`id="${id}-${tag}"`).split(`url(#${id})`).join(`url(#${id}-${tag})`);
    return `<svg class="cl-ic" x="${x}" y="${y}" width="${sz}" height="${sz}" viewBox="0 0 48 48" aria-hidden="true">${u}</svg>`;
  };
  // a bar: width w is the whole capacity; segments are [colour class or colour, amount]
  const bar = (x, y, w, cap, segs, h) => {
    let out = `<rect class="cl-trk" x="${x}" y="${y}" width="${w}" height="${h}" rx="${h / 2}"/>`, cx = x;
    for (const [c, v] of segs) {
      const ww = cap ? Math.min(w - (cx - x), w * v / cap) : 0;
      if (ww < 0.4) continue;
      out += c[0] === "#" || c.startsWith("var") || c.startsWith("color") ? `<rect x="${cx.toFixed(1)}" y="${y}" width="${ww.toFixed(1)}" height="${h}" fill="${c}"/>` : `<rect class="${c}" x="${cx.toFixed(1)}" y="${y}" width="${ww.toFixed(1)}" height="${h}"/>`;
      cx += ww;
    }
    return out;
  };
  const jobCard = (x, y, w, h, col, title, sub, frac, cls) => {
    const tw = Math.floor((w - 20) / (h > 50 ? 6.6 : 6.4));
    return `<rect class="cl-card" x="${x}" y="${y}" width="${w}" height="${h}" rx="9" style="stroke:${col}"/><rect x="${x + 5}" y="${y + 7}" width="4" height="${h - 14}" rx="2" fill="${col}"/>` +
      T(x + 14, y + 20, esc(cut(title, tw)), 12.5, 700, "cl-t") + T(x + 14, y + 36, esc(cut(sub, Math.floor((w - 20) / 5.6))), 11, 500, "cl-m") +
      `<rect class="cl-trk" x="${x + 14}" y="${y + h - 9}" width="${w - 24}" height="3" rx="1.5"/>` +
      (frac != null ? `<rect x="${x + 14}" y="${y + h - 9}" width="${((w - 24) * Math.max(0, Math.min(1, frac))).toFixed(1)}" height="3" rx="1.5" fill="${col}"/>` : "");
  };
  const runSub = (j) => { const l = leftOf(j); return j.state === "paused" ? "paused" : j.state === "link-lost" ? "link lost" : l == null ? (j.elapsed != null ? spanC(j.elapsed) + " so far" : "running") : l <= 0 ? "over its estimate" : "~" + spanC(l) + " left"; };
  const fracOf = (j) => (j.progress && j.progress.frac != null ? j.progress.frac : null);
  // Our share of each part: all of "you" on the node belongs to the running jobs (the node does not say which), split evenly among them.
  const ribbons = (runs, fromX, fromY, ps, px, py, scale) => runs.map((j, k) => ps.map((p, i) => {
    const own = p.ours / runs.length;
    return own > 0.02 ? rib(fromX[k], fromY[k], px[i], py, Math.max(2.5, 22 * own / scale(p)), colOf(j)) : "";
  }).join("")).join("");
  const barSegs = (nj, p) => (nj.run.length ? nj.run.map((j) => [colOf(j), p.ours / nj.run.length]) : [["cl-oth", p.ours]]).concat([["cl-oth", p.oth]]);

  // a job's own tap target: opens that job's sheet, as a job on the PC's map does (the user, 18 Dec 2026)
  const jobG = (j, inner) => `<g class="cl-job" data-jid="${esc(j.id)}" tabindex="0" role="button" aria-label="${esc(j.label || j.name || j.id)}: open this job">${inner}</g>`;
  // The VPN, on the link to the cluster (status key `vpn`, only with `[vpn]` in the config): the time left under the set limit,
  // else how long it has been up. A tap shows when it ends and when it began. `warn`: it ends within VPN_SOON_S or has passed its
  // limit, or it is off while a cluster job waits or runs.
  const VPN_SOON_S = 1800;
  let vpnOpen = false;   // the tapped lines are shown; kept here so a redraw keeps them
  const vpnSpan = (s) => { const m = Math.floor(s / 60); return m < 60 ? `${m} min` : `${Math.floor(m / 60)} h ${String(m % 60).padStart(2, "0")} min`; };
  const vpnRead = (st) => {
    const v = st.vpn;
    if (!v) return null;
    if (v.state === "unknown") return { words: "VPN unknown", detail: null, warn: false };   // the reason is on Machine -> Setup
    if (v.state === "down") return { words: "VPN off", detail: [`${v.exact ? "since" : "seen since"} ${window.vpnAt(v.since)}`], warn: st.jobs.some((j) => j.node && window.JOB_LIVE.includes(j.state)) };
    if (v.state !== "up") throw new Error(`cluster Map: unknown VPN state ${v.state}`);
    // `exact` false: the start is only when the server first saw it up, so the time up is a floor and the time left a ceiling
    const began = `${v.exact ? "began" : "seen since"} ${window.vpnAt(v.since)}`;
    if (v.limit_s == null) return { words: `VPN up ${v.exact ? "" : "at least "}${vpnSpan(v.up_s)}`, detail: [began], warn: false };
    const left = v.limit_s - v.up_s, end = window.vpnAt(v.since + v.limit_s);
    // a limit with minutes in it does not fit beside the link: only whole hours are named
    if (left <= 0) return { words: v.limit_s % 3600 ? "VPN past its limit" : `VPN past its ${v.limit_s / 3600} h limit`, detail: [`limit ended ${v.exact ? "" : "by "}${end}`, began], warn: true };
    return { words: `VPN ${v.exact ? "" : "at most "}${vpnSpan(left)} left`, detail: [`ends ${v.exact ? "" : "by "}${end}`, began], warn: left <= VPN_SOON_S };
  };
  // The link and its words, in the drawing. The tapped lines sit in the free space under them, so nothing moves. Left of the link
  // stays empty: room for one button.
  const vpnLink = (v) => {
    const warn = v && v.warn ? " warn" : "", open = vpnOpen && v && v.detail;
    const link = `<path class="cl-vpn${warn}" d="M195,0 v26"/>`;
    if (!v) return link + T(204, 17, "VPN", 10.5, 700, "cl-m");
    const tap = v.detail ? ` role="button" tabindex="0" aria-expanded="${!!open}"` : "";
    return `${link}<g class="cl-vpnt${warn}"${tap}>` + (v.detail ? `<rect class="hit" x="199" y="0" width="187" height="${open ? 50 : 34}"/>` : "") + T(204, 17, esc(v.words), 11.5, 700, "cl-m") +
      (open ? `<g class="cl-vpnd">${v.detail.map((t, i) => T(204, 32 + i * 13, esc(t), 11, 500, "cl-m")).join("")}</g>` : "") + `</g>`;
  };
  // The same words where no link is drawn (the cluster does not answer): before the not-reachable line.
  const vpnOff = (v, rest, button) => {
    if (!v) return `<div class="cl-off">${rest}</div>`;
    const warn = v.warn ? " warn" : "", open = vpnOpen && v.detail;
    const words = v.detail ? `<button type="button" class="cl-vpnt${warn}" aria-expanded="${!!open}">${esc(v.words)}</button>` : `<span class="cl-vpnt${warn}">${esc(v.words)}</span>`;
    return `<div class="cl-off">${words} · ${rest}${open ? `<div class="cl-vpnd">${v.detail.map((t) => `<div>${esc(t)}</div>`).join("")}</div>` : ""}${button}</div>`;
  };
  function clusterSvg(st, by, nodes) {
    const ok = NODES.filter((n) => nodes[n] && nodes[n].ok);
    const sc = { cpu: Math.max(...ok.map((n) => nodes[n].threads)), ram: Math.max(...ok.map((n) => nodes[n].mem_total / GB)), gpu: Math.max(1, ...ok.flatMap((n) => nodes[n].gpus.map((g) => g.total / 1024))) };
    const all = NODES.flatMap((n) => by[n].run.concat(by[n].queue)), nm = namer(st, all);
    // room only for what is there: queue rows for the longest queue shown, a run row only when a node runs something
    const qn = Math.min(SHOW, Math.max(0, ...NODES.map((n) => by[n].queue.length)));
    const mine = window.storeCluster ? window.storeCluster(62) : { h: 0, html: "" };   // your storage, above the machines
    const cw = 88, gap = 6, x0 = 8, qTop = 62 + mine.h, base = qTop + 26 + qn * 28, jy = base + 8;
    const R = Math.min(2, Math.max(0, ...NODES.map((n) => by[n].run.length)));
    const my = R ? jy + (R - 1) * 54 + 96 : base + 30;
    let s = vpnLink(vpnRead(st)) + T(12, 48, esc(LABEL), 11.5, 800, "cl-cap") + mine.html, maxH = 0;
    NODES.forEach((n, ci) => {
      const x = x0 + ci * (cw + gap), nd = nodes[n], nj = by[n], cx = x + cw / 2, runs = nj.run.slice(0, R);
      let rb = "", g = `<g class="cln" data-node="${n}" tabindex="0" role="button" aria-label="${esc(n)}: open this machine">`, hitAt = g.length;
      nj.queue.slice(0, SHOW).forEach((j, i) => {
        const yq = base - (i + 1) * 28;
        g += jobG(j, `<rect class="cl-wait" x="${x}" y="${yq}" width="${cw}" height="24" rx="9"/>` + T(x + 8, yq + 16, `<tspan font-weight="800">${j.node_place || i + 1}</tspan>  ${esc(cut(nm(j), 11))}`, 10.5, 500, "cl-t"));
      });
      if (nj.queue.length > SHOW) g += T(cx, base - SHOW * 28 - 6, `+${nj.queue.length - SHOW} more`, 10.5, 700, "cl-m", "middle");
      if (!nj.queue.length) g += T(cx, base - 10, "no queue", 10.5, 500, "cl-m", "middle");
      runs.forEach((j, k) => { g += jobG(j, jobCard(x, jy + k * 54, cw, 48, colOf(j), nm(j), runSub(j), fracOf(j))); });
      if (nj.run.length > R) g += T(cx, jy + R * 54 - 2, `+${nj.run.length - R} running`, 10, 600, "cl-m", "middle");
      if (!nd || !nd.ok) {
        g += `<rect class="cl-card" x="${x}" y="${my}" width="${cw}" height="48" rx="9" opacity=".6"/>` + T(x + 9, my + 18, esc(n), 12.5, 800, "cl-t") + T(x + 9, my + 36, "no answer", 10.5, 500, "cl-m");
        maxH = Math.max(maxH, 48);
      } else {
        const ps = parts(nd), h = 30 + 17 * ps.length, px = [];
        maxH = Math.max(maxH, h);
        g += `<rect class="cl-card" x="${x}" y="${my}" width="${cw}" height="${h}" rx="9"/>` + T(x + 9, my + 18, esc(n), 12.5, 800, "cl-t");
        ps.forEach((p, i) => {
          const yy = my + 28 + i * 17, bw = 50 * p.cap / sc[p.kind];
          g += ICON(p.kind, x + 6, yy - 4, 17, `c${ci}${i}`) + bar(x + 30, yy + 1, bw, p.cap, barSegs(nj, p), 7) + `<title>${esc(`${n} · ${p.name}${p.model ? " " + p.model : ""} · ${p.text}`)}</title>`;
          px.push(x + 30 + 50 * (p.ours / 2) / sc[p.kind]);
        });
        rb = ribbons(runs, runs.map(() => cx), runs.map((_, k) => jy + k * 54 + 48), ps, px, my + 0.5, (p) => sc[p.kind]);
        others(nd).slice(0, 2).forEach((o, i) => { g += fig(x + cw - 12 - i * 16, my - 20); });
      }
      // the machine's tap area goes first, under the jobs, so a tap on a job opens the job and a tap elsewhere opens the machine
      s += rb + g.slice(0, hitAt) + `<rect class="hit" x="${x - 2}" y="${qTop}" width="${cw + 4}" height="${my + maxH + 6 - qTop}"/>` + g.slice(hitAt) + `</g>`;
    });
    return { H: my + maxH + 14, html: s };
  }

  // ---------- the page of one machine
  function detailSvg(st, n, nd, nj) {
    const all = nj.run.concat(nj.queue), nm = namer(st, all), ps = parts(nd), ox = others(nd), E = etas(nj);
    let s = "", y = 4;
    const gpus = nd.gpus.map((g) => g.name).filter((v, i, a) => a.indexOf(v) === i).join(" · ");
    s += T(12, y + 16, esc(n), 18, 800, "cl-t") + T(12, y + 34, esc(`${nd.cpu_model} · ${nd.threads} threads · ${nd.gpus.length > 1 ? nd.gpus.length + "× " : ""}${gpus} · ${(nd.mem_total / GB).toFixed(0)} GB RAM`), 11, 500, "cl-m");
    y += 46;
    // the waiting room: the next jobs in start order, with the time the last one should end
    const q = nj.queue, lastEnd = q.length ? E.get(q[q.length - 1].id) : null;
    s += `<rect class="cl-wait" x="196" y="${y}" width="186" height="46" rx="9"/>` + (q.length ? T(210, y + 18, `${q.length} next`, 12, 700, "cl-t") +
      T(210, y + 34, esc(cut(q.slice(0, 3).map((j) => nm(j)).join(", ") + (lastEnd != null ? ` · done ~${hm(Date.now() + lastEnd * 1000)}` : ""), 30)), 10.5, 500, "cl-m") : T(210, y + 28, "no queue", 11, 500, "cl-m"));
    for (let i = 0; i < Math.min(q.length, 8); i++) { const r = Math.floor(i / 4), c = i % 4; s += `<circle cx="${344 + c * 8}" cy="${y + 12 + r * 9}" r="2.6" fill="${colOf(q[i])}" opacity=".8"/>`; }
    y += 58;
    // job cards: ours in the project colour, then one grey card per other person
    const cards = nj.run.map((j) => ({ ours: j })).concat(ox.map((o) => ({ o }))), shown = cards.slice(0, 6), more = cards.length - shown.length;
    const cx = [], cy = y;
    shown.forEach((c, i) => {
      const r = Math.floor(i / 2), k = i % 2, x = 8 + k * 192, yy = y + r * 58;
      if (c.ours) { const j = c.ours; s += jobG(j, jobCard(x, yy, 182, 52, colOf(j), nm(j), `${esc(W.nameOf(j.project))} · ${runSub(j)}`.replace(/&amp;/g, "&"), fracOf(j))); }
      else {
        const o = c.o, bits = o.gpu.map(([g, v]) => `${v.toFixed(0)} GB GPU`).concat(o.cpu >= 0.5 ? [`${Math.round(o.cpu)} thread${Math.round(o.cpu) === 1 ? "" : "s"}`] : [], o.mem >= 2 ? [`${o.mem.toFixed(0)} GB RAM`] : []);
        s += `<rect class="cl-card" x="${x}" y="${yy}" width="182" height="52" rx="9" style="stroke:color-mix(in srgb, var(--ink) 38%, var(--panel))"/><rect class="cl-oth" x="${x + 5}" y="${yy + 7}" width="4" height="38" rx="2"/>` +
          T(x + 14, yy + 20, esc(cut(o.name, 20)), 12.5, 700, "cl-t") + T(x + 14, yy + 36, esc(cut(bits.join(" · "), 28)), 11, 500, "cl-m") + fig(x + 164, yy + 14);
      }
      cx.push({ x: x + 91, y: yy + 52, c });
    });
    const rows = Math.max(1, Math.ceil(shown.length / 2));
    y += rows * 58 + (more > 0 ? 16 : 0);
    if (more > 0) s += T(195, y - 6, `+${more} more`, 10.5, 700, "cl-m", "middle");
    if (!cards.length) { s += T(195, y + 14, "nothing running", 11, 500, "cl-m", "middle"); y += 30; }
    // hardware cards, one per part; the CPU, each GPU and the memory
    const hy = y + 56, m = ps.length, hw = Math.floor((374 - (m - 1) * 7) / m), hx = ps.map((_, i) => 8 + i * (hw + 7));
    const sc = (p) => p.cap;
    const rb = [];
    cx.forEach(({ x, y: fy, c }) => ps.forEach((p, i) => {
      const own = c.ours ? p.ours / nj.run.length : 0;
      if (c.ours) { if (own > 0.02) rb.push(rib(x, fy, hx[i] + hw / 2, hy, Math.max(2.5, 40 * own / sc(p)), colOf(c.ours))); }
      else { const o = c.o; const v = p.kind === "cpu" ? o.cpu : p.kind === "ram" ? o.mem : o.gpu.filter(([g]) => g.endsWith(p.name.replace("GPU ", "#")) || nd.gpus.length === 1).reduce((a, [, b]) => a + b, 0);
        if (v > 0.02) rb.push(rib(x, fy, hx[i] + hw / 2, hy, Math.max(2, 40 * v / sc(p)), "color-mix(in srgb, var(--ink) 38%, var(--panel))")); }
    }));
    s += rb.join("");
    ps.forEach((p, i) => {
      const x = hx[i];
      s += `<rect class="cl-card" x="${x}" y="${hy}" width="${hw}" height="${p.model ? 72 : 60}" rx="9"/>` + bar(x + 10, hy + 10, hw - 20, p.cap, barSegs(nj, p), 8) +
        T(x + 10, hy + 37, p.name, 13.5, 700, "cl-t") + (p.model ? T(x + 10, hy + 51, esc(cut(p.model, Math.floor((hw - 20) / 5.6))), 10.5, 600, "cl-t") : "") +
        T(x + 10, hy + (p.model ? 65 : 52), esc(cut(p.text, Math.floor((hw - 20 - 4) / 5.4))), 10.5, 500, "cl-m") + (hw > 100 ? ICON(p.kind, x + hw - 34, hy + 16, 26, `d${i}`) : "");
    });
    y = hy + 72 + 34;
    // the machine's own time strip: now to the last finish, in half-hours (at least one hour)
    const ends = nj.run.concat(nj.queue).map((j) => [j, E.get(j.id)]).filter(([, t]) => t != null);
    const span = Math.max(3600, Math.ceil(Math.max(0, ...ends.map(([, t]) => t)) / 1800) * 1800);
    s += `<line class="cl-line" x1="12" y1="${y}" x2="378" y2="${y}"/>`;
    [0, 0.5, 1].forEach((f, i) => { s += T(12 + f * 366, y - 8, (i ? "" : "now ") + hm(Date.now() + f * span * 1000), 10.5, i ? 500 : 700, i ? "cl-m" : "cl-t", i === 0 ? "start" : i === 2 ? "end" : "middle"); });
    ends.forEach(([j, t], i) => { const x = 12 + Math.min(1, t / span) * 366; s += `<circle cx="${x.toFixed(1)}" cy="${y}" r="5" fill="${colOf(j)}" stroke="var(--bg, var(--panel))" stroke-width="1.5"/>` + (ends.length <= 5 ? T(Math.max(24, Math.min(366, x)), y + 18 + (i % 2) * 12, esc(cut(nm(j), 14)), 10.5, 600, "cl-t", "middle") : ""); });
    if (!ends.length) s += T(195, y + 20, "no finish times known", 10.5, 500, "cl-m", "middle");
    return { H: y + 44, html: s };
  }

  // ---------- drawing
  function draw() {
    const st = snap, nodes = doc && doc.nodes;
    if (!st || !Array.isArray(st.jobs)) return;
    const by = jobsOf(st), fresh = doc && Date.now() / 1000 - doc.t < STALE_S, reach = fresh && !fetchErr && nodes && NODES.some((n) => nodes[n] && nodes[n].ok);
    let html, h = null;
    const button = window.vpnReHtml ? window.vpnReHtml(true) : "";   // Reconnect, on the VPN line (index.html)
    // your storage stays, with its age, when the machines do not answer or none is drawn
    const stored = () => { const m = window.storeCluster ? window.storeCluster(22) : { h: 0, html: "" };
      return m.h ? `<svg class="st-only" viewBox="0 0 390 ${22 + m.h}" role="group" aria-label="Your storage on the cluster">${T(12, 12, esc(LABEL), 11.5, 800, "cl-cap")}${m.html}</svg>` : ""; };
    if (!doc && !fetchErr) { html = ""; }
    else if (doc && !NODES.length) { html = stored(); }   // no machine drawn
    else if (!reach) {
      const seen = nodes ? Math.max(0, ...NODES.map((n) => (nodes[n] && nodes[n].last_seen) || 0)) : 0;
      html = vpnOff(vpnRead(st), `cluster not reachable${seen ? " · last seen " + hm(seen * 1000) : ""}`, button) + stored();
    } else { const r = clusterSvg(st, by, nodes); h = r.H; html = `${button}<svg viewBox="0 0 390 ${h}" role="group" aria-label="The cluster's machines: their queues, running jobs and load">${r.html}</svg>`; }
    if (html !== sig) { sig = html; host.innerHTML = html; }
    const sh = window.sheetSel && window.sheetSel(), openNode = sh && sh.k === "node" ? sh.name : null;   // the machine page is the sheet's body
    if (openNode) {
      const nd = nodes && nodes[openNode], nj = by[openNode];
      if (!nj) throw new Error(`cluster node sheet: unknown machine ${openNode}`);
      let dh;
      if (!reach || !nd || !nd.ok) dh = `<div class="cl-off">${esc(openNode)} not reachable${nd && nd.last_seen ? " · last seen " + hm(nd.last_seen * 1000) : ""}</div>`;
      else { const r = detailSvg(st, openNode, nd, nj); dh = `<svg viewBox="0 0 390 ${r.H}" role="group" aria-label="${esc(openNode)}: jobs, load and hardware">${r.html}</svg>`; }
      if (dh !== dsig) {   // redrawn only when it changed, and the sheet keeps its scroll
        const sb = document.getElementById("sh-body"), y = sb ? sb.scrollTop : 0;
        dsig = dh; det.innerHTML = dh;
        if (sb) sb.scrollTop = y;
      }
    } else dsig = "";
  }
  window.nodeSheetDraw = draw;   // index.html: the sheet just opened on a machine
  const openSheetOn = (n) => window.openSheet({ t: "node", name: n });
  const openJob = (id) => window.openSheet({ t: "job", id });
  const vpnTap = () => { vpnOpen = !vpnOpen; draw(); };
  host.addEventListener("click", (ev) => {
    if (ev.target.closest && ev.target.closest(".cl-vpnt[aria-expanded]")) { vpnTap(); return; }
    const jb = ev.target.closest && ev.target.closest(".cl-job");
    if (jb) { openJob(jb.dataset.jid); return; }
    const g = ev.target.closest && ev.target.closest(".cln"); if (g) openSheetOn(g.dataset.node);
  });
  host.addEventListener("keydown", (ev) => {
    if (ev.key !== "Enter" && ev.key !== " ") return;
    // the drawing's own tap target; the HTML button clicks itself
    if (ev.target.matches("g.cl-vpnt[aria-expanded]")) { ev.preventDefault(); vpnTap(); host.querySelector(".cl-vpnt").focus(); return; }
    const jb = ev.target.closest && ev.target.closest(".cl-job");
    if (jb && ev.target === jb) { ev.preventDefault(); openJob(jb.dataset.jid); return; }
    const g = ev.target.closest && ev.target.closest(".cln"); if (g && ev.target === g) { ev.preventDefault(); openSheetOn(g.dataset.node); }
  });
  // the machine page: a tap on one of our job cards opens that job
  det.addEventListener("click", (ev) => { const jb = ev.target.closest && ev.target.closest(".cl-job"); if (jb) openJob(jb.dataset.jid); });
  det.addEventListener("keydown", (ev) => { const jb = ev.target.closest && ev.target.closest(".cl-job"); if (jb && ev.target === jb && (ev.key === "Enter" || ev.key === " ")) { ev.preventDefault(); openJob(jb.dataset.jid); } });

  // ---------- feed: the status snapshot (jobs) and the node sample. While the Map is showing the sample is fetched when the status
  // names a new one (index.html `sideFeed`), and at least every ALIVE_S: each fetch keeps the server's sampler running (it stops
  // 15 s after the last one).
  const ALIVE_S = 10;
  let busy = false;
  async function poll() {
    if (busy || sec.hidden || document.hidden) return false;
    busy = true;
    try {
      const r = await fetch("/api/cluster/nodes", { cache: "no-store" });
      if (r.status === 404) { fetchErr = false; if (!doc) doc = null; }   // no sample written yet: the sampler starts now
      else if (!r.ok) throw new Error("HTTP " + r.status);
      else {
        doc = await r.json(); fetchErr = false;
        if (!Array.isArray(doc.cluster_nodes) || typeof doc.cluster_label !== "string") throw new Error("the nodes answer lacks cluster_nodes or cluster_label");
        NODES = doc.cluster_nodes; LABEL = doc.cluster_label;
      }
    } catch (e) { fetchErr = true; }
    busy = false;
    draw();
    return !fetchErr;
  }
  window.addEventListener("status", (ev) => { snap = ev.detail || snap; draw(); });
  window.addEventListener("storage-doc", () => draw());
  window.addEventListener("vpnre", () => draw());   // the Reconnect button's place changed
  // no cluster configured: the first answer says so and the polling stops (a reload picks up a cluster added later)
  const none = () => doc && Array.isArray(doc.cluster_nodes) && !doc.cluster_nodes.length;
  const feed = window.sideFeed("nodes_ver", ALIVE_S, () => !sec.hidden && !none(), poll);   // the first fetch is the feed's
  const pollT = setInterval(() => {
    if (none()) { clearInterval(pollT); return; }
    feed.tick();
    if (!sec.hidden && !document.hidden) draw();   // the sample's age (STALE_S) is looked at as often as before
  }, POLL_MS);
})();
