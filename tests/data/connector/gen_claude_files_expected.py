import json, os, sys, shutil, importlib.util
from pathlib import Path
"""Makes the tree of tests/connector.rs `the_claude_files_map_equals_the_python_scan_of_the_same_tree` in a new folder and prints what the
Python workstation's `claude_scan` says of it (claude_files_expected.json is that answer without `root`).
    gen_claude_files_expected.py NEW_FOLDER PYTHON_WORKSTATION_CHECKOUT"""
root = Path(sys.argv[1])

if root.exists(): sys.exit("exists")
def w(p, t): 
    p = root / p; p.parent.mkdir(parents=True, exist_ok=True); p.write_text(t)
w("Code/CLAUDE.md", "a\nb")
w("Code/alpha/CLAUDE.md", "@AGENTS.md\n")
w("Code/alpha/AGENTS.md", "one\ntwo\nthree\n")
w("Code/beta/sub/CLAUDE.local.md", "x\n\ny\n")
(root/"Code/gamma").mkdir(parents=True)
w("Code/node_modules/x/CLAUDE.md", "pruned\n")
w("Code/.hidden/CLAUDE.md", "hidden\n")
w("Code/deep/a/b/c/d/CLAUDE.md", "four below deep\n")      # depth 4 below deep: reached (deep=0, a=1, b=2, c=3, d=4)
w("Code/deep2/a/b/c/d/e/CLAUDE.md", "five below\n")        # one level too deep
w(".claude/CLAUDE.md", "global\n")
os.symlink("../alpha/CLAUDE.md", root/"Code/delta_link.md") if False else None
(root/"Code/delta").mkdir()
os.symlink("../alpha/CLAUDE.md", root/"Code/delta/CLAUDE.md")
w("Code/empty/CLAUDE.md", "")
w("opt/tool/CLAUDE.md", "tool notes\n")
spec = importlib.util.spec_from_file_location("job", str(Path(sys.argv[2]) / "job.py")); job = importlib.util.module_from_spec(spec); spec.loader.exec_module(job)
v = job.claude_scan(sides=(("WSL", "SHOWN", str(root), ("Code", "opt")),))
print(json.dumps(v["sides"][0], sort_keys=True))
