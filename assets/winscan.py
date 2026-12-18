r"""Folder sizes of one Windows drive, as a pruned tree. Runs on the Windows side (python.exe; NTFS through /mnt is
far too slow from WSL). Standard library only, one thread, idle CPU and background I/O priority.

    python.exe -I - C:\ [--pin PATH ...]   (the script is piped on stdin; JSON tree on stdout, progress on stderr)

A node is {"n": name, "s": bytes, "c": [children], "o": bytes in the smaller folders and loose files folded into
"other"}. Children are folders, plus single files over BIG. Reparse points (junctions, symlinks, OneDrive
placeholders) are never followed. Unreadable folders are counted, not listed.
"""
import json
import os
import sys
import time

DEPTH = 4            # levels below the drive root kept in the output
TOP = 12             # children kept per folder, by size
MIN = 512 * 2**20    # a child under this folds into "other"
BIG = 1 * 2**30      # a single file this large is listed on its own
HARDLINK_MIN = 1 * 2**20   # files from this size up are checked for hard links
REPARSE = 0x400


def prune(node, depth=0, keep=(), path=(), top=TOP, floor=MIN, max_depth=DEPTH):
    """Cut a full tree down: at most `top` children over `floor` bytes (the rest, and files, fold into "o"); nothing
    deeper than `max_depth`, except along a path in `keep`, which survives whatever its size or depth."""
    kids = node.get("c", [])
    here = path + (node["n"],)
    keepers = [k for k in kids if any(p[:len(here) + 1] == here + (k["n"],) for p in keep)]
    ranked = sorted((k for k in kids if k not in keepers), key=lambda k: -k["s"])
    chosen = keepers + [k for k in ranked if k["s"] >= floor][:max(0, top - len(keepers))]
    out = {"n": node["n"], "s": node["s"]}
    if depth >= max_depth and not keepers:
        chosen = []
    if chosen:
        chosen.sort(key=lambda k: -k["s"])
        out["c"] = [prune(k, depth + 1, keep, here, top, floor, max_depth) for k in chosen]
    rest = node["s"] - sum(k["s"] for k in chosen)
    if rest > 0 and not node.get("f"):
        out["o"] = rest
    if node.get("f"):
        out["f"] = True
    return out


def walk(root, pins, state):
    """Full tree below `root` as {"n","s","c"}; `state` collects counters. Sizes are file sizes, not allocated."""
    stack = [(root, {"n": os.path.basename(root.rstrip("\\")) or root, "s": 0, "c": []})]
    top = stack[0][1]
    parents = {id(top): None}
    order = []
    while stack:
        path, node = stack.pop()
        order.append(node)
        own = 0
        try:
            it = os.scandir(path)
        except OSError:
            state["unreadable"] += 1
            continue
        with it:
            while True:
                try:
                    e = next(it)
                except StopIteration:
                    break
                except OSError:
                    state["unreadable"] += 1
                    break
                try:
                    st = e.stat(follow_symlinks=False)
                    if getattr(st, "st_file_attributes", 0) & REPARSE or e.is_symlink():
                        continue
                    if e.is_dir(follow_symlinks=False):
                        child = {"n": e.name, "s": 0, "c": []}
                        parents[id(child)] = node
                        node["c"].append(child)
                        stack.append((e.path, child))
                        continue
                    sz = st.st_size
                    if sz >= HARDLINK_MIN:
                        # scandir leaves st_nlink/st_ino zero on Windows; a real stat shows hard links (conda and pixi
                        # environments, WinSxS), which are counted once, in the first folder that reaches them.
                        try:
                            full = os.stat(e.path)
                        except OSError:
                            full = None      # locked file: count it as it is
                        if full is not None and full.st_nlink > 1:
                            key = (full.st_dev, full.st_ino)
                            if key in state["links"]:
                                state["hardlinked"] += sz
                                continue
                            state["links"].add(key)
                except OSError:
                    state["unreadable"] += 1
                    continue
                own += sz
                state["files"] += 1
                state["bytes"] += sz
                if sz >= BIG or e.path.lower() in pins:
                    node["c"].append({"n": e.name, "s": sz, "f": True})
        node["own"] = own
        now = time.monotonic()
        if now - state["tick"] > 2:
            state["tick"] = now
            print(f"PROGRESS {state['bytes']} {state['files']}", file=sys.stderr, flush=True)
    # sizes bottom-up: children were appended after their parent, so walk the visit order backwards
    for node in reversed(order):
        # a listed big file is already in "own"
        node["s"] = node.pop("own", 0) + sum(c["s"] for c in node["c"] if not c.get("f"))
    return top


def lower_priority():
    try:
        import ctypes
        k = ctypes.windll.kernel32
        k.SetPriorityClass(k.GetCurrentProcess(), 0x40)             # IDLE_PRIORITY_CLASS
        k.SetPriorityClass(k.GetCurrentProcess(), 0x00100000)       # PROCESS_MODE_BACKGROUND_BEGIN: low I/O priority
    except Exception:
        pass


def cpu_seconds():
    t = os.times()
    return t.user + t.system


def main(argv):
    root, pins = argv[0], []
    i = 1
    while i < len(argv):
        if argv[i] == "--pin":
            pins.append(argv[i + 1])
            i += 2
        else:
            i += 1
    lower_priority()
    t0 = time.time()
    state = {"unreadable": 0, "files": 0, "bytes": 0, "tick": time.monotonic(), "links": set(), "hardlinked": 0}
    low = {p.lower() for p in pins}
    tree = walk(root, low, state)
    keep = [tuple(q for q in p[len(root):].split("\\") if q) for p in pins if p.lower().startswith(root.lower())]
    tree["n"] = root.rstrip("\\")
    keep = [(tree["n"],) + k for k in keep]
    out = prune(tree, 0, keep)
    json.dump({"tree": out, "files": state["files"], "unreadable": state["unreadable"], "hardlinked": state["hardlinked"],
               "took": round(time.time() - t0, 1), "cpu": round(cpu_seconds(), 1)}, sys.stdout)


if __name__ == "__main__":
    main(sys.argv[1:])
