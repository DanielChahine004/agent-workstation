#!/usr/bin/env python3
"""Expected values for tests/upstream.rs, computed by the Python workstation (the reference): the inputs below go through Python's own
functions and the answers go to cases.json next to this file.

    JOB_PY_ROOT=<Python workstation checkout> python3 make_expected.py

Inputs are shaped as GitHub, Bugzilla and the ledger answer; nothing here calls the network (the fetchers are injected).
"""
import copy
import importlib.util
import json
import os
import sys
import tempfile
import time
from pathlib import Path

root = Path(os.environ["JOB_PY_ROOT"])
tmp = Path(tempfile.mkdtemp(prefix="upstream_cases_"))
os.environ["JOBS_STATE"] = str(tmp / "state")
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("job", root / "job.py")
job = importlib.util.module_from_spec(spec)
spec.loader.exec_module(job)
HERE = Path(__file__).resolve().parent
NOW = job._gh_ts("2026-11-27T12:00:00Z")
ts = lambda d: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(NOW - d * 86400))
U = lambda login, bot=False: {"login": login, "__typename": "Bot" if bot else "User"}


def pr(repo, n=7, **kw):
    p = {"repository": {"nameWithOwner": repo}, "number": n, "title": f" PR {n} ", "url": f"https://github.com/{repo}/pull/{n}", "isDraft": False,
         "state": "OPEN", "mergedAt": None, "closedAt": None, "updatedAt": ts(1), "createdAt": ts(10), "reviewDecision": None, "mergeable": "MERGEABLE",
         "author": U("me"), "headRefOid": "d" * 40, "changedFiles": 3, "additions": 10, "deletions": 4,
         "commits": {"nodes": [{"commit": {"committedDate": ts(2), "statusCheckRollup": {"state": "SUCCESS", "contexts": {
             "checkRunCountsByState": [{"state": "SUCCESS", "count": 4}, {"state": "FAILURE", "count": 1}, {"state": "WEIRD", "count": 2}],
             "statusContextCountsByState": [{"state": "PENDING", "count": 1}]}}}}]},
         "reviews": {"nodes": []}, "comments": {"nodes": []}, "reviewThreads": {"totalCount": 0, "nodes": []}, "reviewRequests": {"totalCount": 0}}
    p.update(kw)
    return p


def rollup(state):
    return {"nodes": [{"commit": {"committedDate": ts(2), "statusCheckRollup": {"state": state}}}]}


cmt = lambda who, d, bot=False: {"author": U(who, bot), "createdAt": ts(d)}
PR_CASES = [
    ("changes requested", pr("a/b", reviewDecision="CHANGES_REQUESTED"), 0.0),
    ("ci failing", pr("celeritas-project/celeritas", commits=rollup("FAILURE")), 0.0),
    ("conflict", pr("geant4/geant4", mergeable="CONFLICTING"), 0.0),
    ("two new comments", pr("a/b-c_d", comments={"nodes": [cmt("rev", 1), cmt("rev2", 0.5), cmt("codecov[bot]", 0.2, True), cmt("me", 3)]}), 0.0),
    ("comment seen", pr("a/b", comments={"nodes": [cmt("rev", 1)]}), NOW - 3600),
    ("comment before my commit", pr("a/b", comments={"nodes": [cmt("rev", 5)]}), 0.0),
    ("thread open and resolved", pr("a/b", reviewThreads={"totalCount": 2, "nodes": [
        {"isResolved": False, "comments": {"nodes": [cmt("rev", 1)]}}, {"isResolved": True, "comments": {"nodes": [cmt("rev", 0.5)]}}]}), 0.0),
    ("review commented", pr("a/b", reviews={"nodes": [{"author": U("rev"), "state": "COMMENTED", "submittedAt": ts(1)},
                                                       {"author": U("rev2"), "state": "APPROVED", "submittedAt": ts(0.5)}]}), 0.0),
    ("approved", pr("a/b", reviewDecision="APPROVED"), 0.0),
    ("ci running", pr("a/b", commits=rollup("PENDING")), 0.0),
    ("draft", pr("a/b", isDraft=True, commits={"nodes": []}), 0.0),
    ("waiting 10 days", pr("a/b", commits={"nodes": [{"commit": {"committedDate": ts(10)}}]}), 0.0),
    ("waiting 1 day", pr("a/b", createdAt=ts(1.5), commits={"nodes": [{"commit": {"committedDate": ts(1.2)}}]}), 0.0),
    ("merged", pr("a/b", state="MERGED", mergedAt=ts(2)), 0.0),
    ("closed", pr("a/b", state="CLOSED", closedAt=ts(0.1)), 0.0),
    ("closed no time", pr("a/b", state="CLOSED"), 0.0),
    ("no figures", pr("a/b", changedFiles=None, additions="x", reviewThreads={"totalCount": 30, "nodes": []}, commits={"nodes": [{"commit": {}}]}), 0.0),
]
REQ_CASES = [{"repository": {"nameWithOwner": "x/y_z"}, "number": 3, "title": "T", "url": "u", "isDraft": False, "state": "OPEN", "updatedAt": ts(1), "createdAt": ts(2), "author": {"login": "bob"}},
             {"repository": {"nameWithOwner": "x/y"}, "number": 4, "title": "T", "url": "u", "isDraft": True, "state": "OPEN", "updatedAt": ts(1), "createdAt": ts(2), "author": None}]
repo_node = lambda name, state, br="main", pushed=1: {"nameWithOwner": name, "isArchived": False, "pushedAt": ts(pushed), "defaultBranchRef": {
    "name": br, "target": {"statusCheckRollup": {"state": state}, "committedDate": ts(0.5), "messageHeadline": "h" * 200, "url": ""}}}
CI_CASES = [repo_node("me/a", "FAILURE"), repo_node("me/b", "PENDING", ""), repo_node("me/c", "SUCCESS"), repo_node("me/d", None)]

out = {"now": NOW}
out["pr_items"] = [{"name": n, "pr": p, "me": "me", "seen": s, "item": job.gh_pr_item(p, "me", NOW, s)} for n, p, s in PR_CASES]
out["req_items"] = [{"pr": p, "item": job.gh_requested_item(p)} for p in REQ_CASES]
out["ci_items"] = [{"repo": r, "item": job.gh_ci_item(r, NOW)} for r in CI_CASES]
out["labels"] = {n: job.repo_label(n) for n in ["Celeritas-Project/Celeritas", "geant4/geant4", "me/alpha_g4", "me/a--b", "x", "a/"]}
out["queries"] = {"prs": job.gh_query_prs("me", "2026-11-13"), "view": job.gh_view_query("o/r-1", 12)}
out["clean"] = [[t, n, job.gh_clean(t, n)] for t, n in [("a `code` **bold** @who x  y\n z", 260), ("word " * 100, 20), ("x" * 50, 10), ("$`m`$ __u__ @a_b-c", 260)]]

# --- the picture of one pull request
files = [
    {"filename": "a.py", "status": "modified", "additions": 3, "deletions": 1, "patch": "@@ -1,3 +1,4 @@ def f():\n a\n-b\n+c\n+d\n e\n@@ -20,2 +21,2 @@\n x\n-y\n+z"},
    {"filename": "new.cc", "status": "added", "additions": 9, "deletions": 0, "patch": "@@ -0,0 +1,9 @@\n+// licence\n+// more\n+\n+int main() {}\n+x\n+y\n+z\n+w\n+v"},
    {"filename": "bin.png", "status": "added", "additions": 0, "deletions": 0},
    {"filename": "r.md", "status": "renamed", "additions": 0, "deletions": 0, "patch": "@@ -1 +1 @@\n context only"},
    {"status": "no name"},
]
out["view_files"] = {"rest": files, "files": job.gh_view_files(files)}
chk = lambda **c: {"statusCheckRollup": {"state": "SUCCESS", "contexts": {"checkRunCountsByState": [{"state": k, "count": v} for k, v in c.items()], "statusContextCountsByState": []}}}
commit = lambda oid, d, par=1, ci=None, **kw: {"commit": dict({"oid": oid, "committedDate": ts(d), "messageHeadline": f"subject {oid}", "additions": 2, "deletions": 1,
                                                                 "changedFilesIfAvailable": 1, "parents": {"totalCount": par}}, **(ci or {}), **kw)}
commits = [commit("c1", 6), commit("c2", 5, ci=chk(SUCCESS=3)), commit("c3", 4, 2), commit("c4", 3, ci=chk(FAILURE=1, SUCCESS=2)), commit("c5", 2), commit("c6", 1, ci=chk(PENDING=2))]
tail = [{"commit": {"oid": "c4", "statusCheckRollup": {"contexts": {"nodes": [{"__typename": "CheckRun", "name": "build", "conclusion": "FAILURE"},
                                                                          {"__typename": "StatusContext", "context": "lint", "state": "ERROR"},
                                                                          {"__typename": "CheckRun", "name": "ok", "conclusion": "SUCCESS"}]}}}}]
rv = lambda i, d, body="", user="rev", state="COMMENTED": {"databaseId": i, "state": state, "submittedAt": ts(d), "body": body, "author": U(user)}
cm = lambda i, d, body, user: {"databaseId": i, "createdAt": ts(d), "body": body, "author": U(user)}
tc = lambda i, d, body, user, rid, reply=None: {"databaseId": i, "createdAt": ts(d), "body": body, "author": U(user), "pullRequestReview": {"databaseId": rid}, "replyTo": reply}
vpr = {"number": 7, "title": " My PR ", "state": "OPEN", "isDraft": False, "updatedAt": ts(0.5), "headRefOid": "feedbeef" * 5, "changedFiles": 4, "additions": 12, "deletions": 5,
       "commits": {"totalCount": 6, "nodes": commits}, "tail": {"nodes": tail},
       "comments": {"nodes": [cm(1, 4, "plain `x` @alice", "alice"), cm(2, 3, "mine", "me"), cm(3, 2, "later", "carol"), cm(4, 2, "bot", "ci[bot]", ), {"createdAt": ts(1), "body": "no id", "author": None}]},
       "reviews": {"nodes": [rv(10, 3.5, "looks **odd**", "rev"), rv(11, 3, "", "rev2"), rv(12, 2.5, "mine", "me"), rv(13, 2, "pending", "rev3", "PENDING"), rv(14, 2, "x", "x[bot]")]},
       "reviewThreads": {"totalCount": 3, "nodes": [
           {"isResolved": False, "path": "a.py", "line": 12, "originalLine": 10, "comments": {"nodes": [tc(20, 3.5, "fix this", "rev", 10), tc(21, 3.4, "done", "me", 10, {"databaseId": 20})]}},
           {"isResolved": True, "path": "b.py", "line": None, "originalLine": 4, "comments": {"nodes": [tc(22, 3, "ok?", "rev2", 11)]}},
           {"isResolved": False, "path": "c.py", "line": None, "originalLine": None, "comments": {"nodes": [tc(23, 3, "again", "rev2", 11, {"databaseId": 22})]}}]}}
old_view = {"revs": [{"oid": "c2", "ci": {"pass": 1, "fail": 0, "stop": 0, "skip": 0, "pend": 0}}, {"oid": "c6", "ci": {"pass": 0, "fail": 0, "stop": 0, "skip": 0, "pend": 1}}]}
out["view"] = {"data": {"repository": {"pullRequest": vpr}}, "me": "me", "rest": files, "old": old_view, "now": NOW,
               "view": job.gh_view_build({"repository": {"pullRequest": vpr}}, "me", files, NOW, old_view)}
nc = copy.deepcopy(vpr)
nc["commits"] = {"totalCount": 2, "nodes": [commit("n1", 3, ci={"statusCheckRollup": None}), commit("n2", 2, ci={"statusCheckRollup": None})]}
nc["tail"] = {"nodes": []}
nc["reviewThreads"] = {"totalCount": 90, "nodes": []}
out["view_noci"] = {"data": {"repository": {"pullRequest": nc}}, "view": job.gh_view_build({"repository": {"pullRequest": nc}}, "me", [], NOW, None)}
many = copy.deepcopy(vpr)
many["commits"] = {"totalCount": 70, "nodes": [commit(f"m{i}", 30 - i / 4, ci={"statusCheckRollup": None}) for i in range(14)]}
many["tail"] = {"nodes": []}
out["view_many"] = {"data": {"repository": {"pullRequest": many}}, "view": job.gh_view_build({"repository": {"pullRequest": many}}, "me", [], NOW, None)}
for k in ("view", "view_noci", "view_many"):
    out[k]["view"].pop("t", None)
    out[k]["view"]["t"] = int(NOW)

# --- the poll: GitHub.build, mark_seen, view lookup
d = tempfile.mkdtemp(prefix="gh_")
queries = []
poll_open = [pr("o/r", 1, comments={"nodes": [cmt("rev", 1)]}), pr("me/own", 2), pr("celeritas-project/celeritas", 3, mergeable="UNKNOWN"), pr("Other/X", 4, reviewDecision="APPROVED")]
poll_data = {"open": {"nodes": poll_open}, "recent": {"nodes": [pr("o/r", 9, state="MERGED", mergedAt=ts(3)), pr("o/r", 10, state="CLOSED", closedAt=ts(20), updatedAt=ts(20))]},
             "requested": {"nodes": REQ_CASES}}
repo_data = {"viewer": {"repositories": {"nodes": [repo_node("me/a", "FAILURE"), repo_node("me/old", "FAILURE", pushed=40), repo_node("me/ok", "SUCCESS")]}}}


def run(q):
    queries.append(q)
    if "viewer { login }" in q and "search(" not in q and "repositories" not in q:
        return {"viewer": {"login": "me"}}
    return poll_data if "search(" in q else repo_data


g = job.GitHub(None, path=os.path.join(d, "g.json"), run=run, get=lambda p: [])
g.poll(NOW)
st = g.snapshot()[1]
out["poll"] = {"open": poll_data["open"], "recent": poll_data["recent"], "requested": poll_data["requested"], "repos": repo_data, "now": NOW, "login": "me", "state": st,
               "queries": [q if "viewer { login }" in q and len(q) < 40 else None for q in queries][:1]}
code1 = g.mark_seen("o/r", 1, NOW + 5)
st2 = g.snapshot()[1]
out["seen"] = {"first": [code1[0], code1[1]], "state_after": st2, "again": list(g.mark_seen("o/r", 1, NOW + 6)), "unknown": list(g.mark_seen("o/zz", 1, NOW)),
               "seen_file": json.loads((Path(d) / "pr_seen.json").read_text()), "now": NOW + 5}
# the picture lookup (state must hold stamps): fetch the pictures through injected runners
vq = []


def run_views(q):
    vq.append(q)
    return {"repository": {"pullRequest": vpr}}


out["view_lookup"] = {"loading": {f"{repo}#{n}": g.view(repo, n) for (repo, n) in [("o/r", 1), ("O/R", 1), ("o/r", 99), ("me/own", 2)]}}
g.run, g.get = run_views, (lambda p: files)
fetched = [g.refresh_views(NOW), g.refresh_views(NOW + 180)]
out["view_lookup"]["fetched"] = fetched
out["view_lookup"]["after"] = {f"{repo}#{n}": g.view(repo, n) for (repo, n) in [("o/r", 1), ("O/R", 1), ("o/r", 99), ("me/own", 2), ("celeritas-project/celeritas", 3), ("Other/X", 4), ("o/r", 9), ("o/r", 10), ("x/req", 3)]}
out["view_lookup"]["views_file"] = json.loads((Path(d) / "pr_views.json").read_text())
out["view_lookup"]["query_example"] = vq[0]
g.run = lambda q: (_ for _ in ()).throw(RuntimeError("boom\nsecond line"))
g.views.clear()
errs = []
for k in range(4):
    g.refresh_views(NOW + 360 + 180 * k)
    errs.append({kk: g.view(*kk.split("#"))[1] for kk in ["me/own#2"]} | {"calls": g.view_calls})
out["view_lookup"]["failing"] = errs

# --- the upstream poll: GitHub items
items = {"github_pr:o/r:5": {"kind": "github_pr", "repo": "o/r", "number": 5, "url": "https://github.com/o/r/pull/5", "slugs": ["a", "b"]},
         "github_issue:o/r:6": {"kind": "github_issue", "repo": "o/r", "number": 6, "url": "https://github.com/o/r/issues/6", "slugs": []},
         "github_pr:o/gone:9": {"kind": "github_pr", "repo": "o/gone", "number": 9, "url": "u", "slugs": []}}
nodes = lambda *x: {"nodes": list(x)}
c = lambda i, who, body: {"id": i, "body": body, "author": {"login": who} if who else None}
gh_data1 = {"viewer": {"login": "Me"},
            "r0": {"pullRequest": {"state": "OPEN", "reviewDecision": None, "comments": nodes(c("C1", "rev", "first")), "reviews": nodes(),
                                   "reviewThreads": nodes({"comments": nodes(c("C2", "rev", "inline"))}),
                                   "commits": nodes({"commit": {"statusCheckRollup": {"state": "PENDING"}}})}},
            "r1": {"issue": {"state": "OPEN", "comments": nodes(c("I1", "me", "mine"))}}, "r2": {"pullRequest": None}}
gh_data2 = {"viewer": {"login": "Me"},
            "r0": {"pullRequest": {"state": "MERGED", "reviewDecision": "APPROVED", "comments": nodes(c("C1", "rev", "first"), c("C3", "ME", "mine"), c("C4", None, "  new   words\n here ")),
                                   "reviews": nodes({"id": "R1", "state": "CHANGES_REQUESTED", "body": "", "author": {"login": "rev"}}, {"id": "R2", "state": "PENDING", "body": "", "author": {"login": "p"}}),
                                   "reviewThreads": nodes({"comments": nodes(c("C2", "rev", "inline"))}),
                                   "commits": nodes({"commit": {"statusCheckRollup": {"state": "FAILURE"}}})}},
            "r1": {"issue": {"state": "CLOSED", "comments": nodes(c("I1", "me", "mine"), c("I2", "bob", "x" * 400))}}, "r2": {"pullRequest": None}}
seq = [gh_data1, gh_data2]
w = job.UpstreamWatch(watchlist=lambda: list(items.values()), gql=lambda q: seq.pop(0), http_get=lambda u: "", clock=lambda: NOW, agents=lambda: [], send=lambda r: (True, []))
qs = []
w.gql = lambda q: (qs.append(q), seq.pop(0))[1]
s1 = w.github(items, {}, NOW)
s2 = w.github(items, s1[0], NOW + 600)
out["gh_watch"] = {"items": items, "data": [gh_data1, gh_data2], "now": NOW, "first": list(s1), "second": list(s2), "query": qs[0]}
out["gh_watch"]["query_items"] = [[v["kind"], v["repo"], v["number"]] for v in items.values()]

# --- the upstream poll: Bugzilla
bz_items = {"bugzilla:b:11": {"kind": "bugzilla", "repo": "b", "number": 11, "url": "https://bugzilla-geant4.web.cern.ch/show_bug.cgi?id=11", "slugs": ["s"]},
            "bugzilla:b:12": {"kind": "bugzilla", "repo": "b", "number": 12, "url": "https://bugzilla-geant4.web.cern.ch/show_bug.cgi?id=12", "slugs": []}}
base = "https://bugzilla-geant4.web.cern.ch/"
csv1 = "﻿bug_id,bug_status,resolution,changeddate\n11,NEW,,2026-11-01 10:00:00\n12,NEW,,2026-11-01 11:00:00\n"
xml_bug = lambda i, status, res, comments, reporter="rep@x.org": (f'<bug><bug_id>{i}</bug_id><bug_status>{status}</bug_status><resolution>{res}</resolution><reporter>{reporter}</reporter>'
                                                                 f'<delta_ts>2026-11-0{i - 10} 10:00:00</delta_ts>' + "".join(comments) + "</bug>")
xcom = lambda cid, who, name, text, private="0": f'<long_desc isprivate="{private}"><commentid>{cid}</commentid><who name="{name}">{who}</who><thetext>{text}</thetext></long_desc>'
xml1 = '<?xml version="1.0"?><bugzilla>' + xml_bug(11, "NEW", "", [xcom(1, "rep@x.org", "Rep", "desc")]) + xml_bug(12, "NEW", "", []) + "</bugzilla>"
csv2 = "bug_id,bug_status,resolution,changeddate\n11,RESOLVED,FIXED,2026-11-02 10:00:00\n12,NEW,,2026-11-01 11:00:00\n"
xml2 = ('<?xml version="1.0"?><bugzilla>' + xml_bug(11, "RESOLVED", "FIXED", [xcom(1, "rep@x.org", "Rep", "desc"), xcom(2, "dev@x.org", "Dev &amp; Co", "fixed &lt;now&gt;   please"),
                                                                               xcom(3, "x@x.org", "a@b", "anon"), xcom(4, "y@x.org", "Y", "private", "1")]) + "</bugzilla>")
http_calls = []
answers = {}


def http(u):
    http_calls.append(u)
    for k, v in answers.items():
        if k in u:
            return v
    raise RuntimeError("HTTP 500")


w2 = job.UpstreamWatch(watchlist=lambda: [], gql=lambda q: {}, http_get=http, clock=lambda: NOW, agents=lambda: [], send=lambda r: (True, []))
answers.update({"buglist.cgi": csv1, "show_bug.cgi": xml1})
b1 = w2.bugzilla(bz_items, {}, NOW)
answers.update({"buglist.cgi": csv2, "show_bug.cgi": xml2})
b2 = w2.bugzilla(bz_items, b1[0], NOW + 3600)
answers.clear()
b3 = w2.bugzilla(bz_items, b2[0], NOW + 7200)
answers.update({"buglist.cgi": "nothing,here\n"})
b4 = w2.bugzilla(bz_items, b2[0], NOW + 7200)
out["bugzilla"] = {"items": bz_items, "csv": [csv1, csv2], "xml": [xml1, xml2], "first": list(b1), "second": list(b2), "failed": list(b3), "bad_csv": list(b4),
                   "urls": http_calls, "now": NOW, "label": job.UpstreamWatch.bz_label(base, 11)}

# --- the state file: block, mark seen, turn text
doc = {"last": {"t": int(NOW) - 30, "ok": False, "errors": ["GitHub: boom", "x"], "watched": 4},
       "news": [{"id": "0123456789ab", "t": int(NOW) - 100, "source": "S1", "text": "t" * 200, "url": "u1", "read": False},
                {"id": "abcdef012345", "t": int(NOW) - 200, "source": "S2", "text": "t2", "url": "u2", "read": True},
                {"id": "111111111111", "t": int(NOW) - 300, "source": "S3", "text": "t3", "url": "u3"}] + [{"id": f"{i:012x}", "t": int(NOW) - i, "source": "S", "text": "x", "url": "u"} for i in range(1000, 1012)],
       "items": {}}
job.UPSTREAM_FILE = tmp / "upstream_watch.json"
job.UPSTREAM_FILE.write_text(json.dumps(doc))
job._up_cache[:] = [None, None]
out["block"] = {"doc": doc, "block": job.upstream_block()}
agents = [{"id": "sess-1", "name": "Upstream manager"}, {"id": "sess-2", "name": "Other"}]
out["turn_text"] = {"now": NOW, "agents": agents, "cases": [[sid, job.upstream_turn_text(sid, agents, NOW)] for sid in ["sess-1", "sess-2", "nope", ""]]}
doc2 = {"last": {"t": int(NOW) - 13 * 3600, "ok": True, "errors": [], "watched": 1}, "news": []}
job.UPSTREAM_FILE.write_text(json.dumps(doc2))
job._up_cache[:] = [None, None]
out["turn_text"]["stale"] = {"doc": doc2, "text": job.upstream_turn_text("sess-1", agents, NOW)}
out["ago"] = [[x, job.upstream_ago(x)] for x in [0, 89, 90, 5399, 5400, 172799, 172800, 1e7, -5]]
out["watchlist"] = {"text": "bugzilla\tgeant4\t12\thttps://x/show_bug.cgi?id=12\ta,b\ngithub_pr\to/r\t5\tu\t\ngithub_issue\tbad repo\t5\tu\ts\nbugzilla\tz\tx\tu\ts\nshort\tline\ngithub_pr\to/r.x_y-z\t7\tu\ts,,t\n",
                    "parsed": job.upstream_parse_watchlist("bugzilla\tgeant4\t12\thttps://x/show_bug.cgi?id=12\ta,b\ngithub_pr\to/r\t5\tu\t\ngithub_issue\tbad repo\t5\tu\ts\nbugzilla\tz\tx\tu\ts\nshort\tline\ngithub_pr\to/r.x_y-z\t7\tu\ts,,t\n")}

# --- the experimental build file
xb = tmp / "xb"
xb.mkdir()
good = {"schema": 1, **{k: k + "-v" for k in job.XB_FIELDS}, "changes": [{"commit": "abc", "title": "t", "kind": "fix", "row": 1, "extra": 5}, {"commit": "def", "title": "u", "kind": "feature"}]}
cases = {"good": good, "schema2": dict(good, schema=2), "missing": {k: v for k, v in good.items() if k not in ("branch", "n_changes")}, "list": [1],
         "bad_change": dict(good, changes=[{"commit": "a", "title": "t"}]), "not_list": dict(good, changes={"a": 1}), "true_schema": dict(good, schema=True)}
xbo = {}
for name, d_ in cases.items():
    (xb / f"{name}.json").write_text(json.dumps(d_))
    xbo[name] = {"doc": d_, "view": json.loads(json.dumps(job.exp_build_view(str(xb / f"{name}.json")))).__repr__()}
for name, v_ in list(xbo.items()):
    v_["view"] = job.exp_build_view("<<PATH>>/x.json") if False else None
out["exp_build"] = {"cases": {n: {"doc": v["doc"]} for n, v in xbo.items()}}
# the views carry the file path: store them with the path replaced by a marker
for name, d_ in cases.items():
    p_ = str(xb / f"{name}.json")
    out["exp_build"]["cases"][name]["view"] = json.loads(json.dumps(job.exp_build_view(p_)).replace(p_, "<PATH>"))
(xb / "bad.json").write_text("{not json")
p_ = str(xb / "bad.json")
out["exp_build"]["bad_json"] = json.loads(json.dumps(job.exp_build_view(p_)).replace(p_, "<PATH>"))
p_ = str(xb / "missing.json")
out["exp_build"]["missing_file"] = json.loads(json.dumps(job.exp_build_view(p_)).replace(p_, "<PATH>"))
out["exp_build"]["unset"] = job.exp_build_view("")

(HERE / "cases.json").write_text(json.dumps(out, indent=1, sort_keys=False) + "\n")
print("wrote", HERE / "cases.json")
