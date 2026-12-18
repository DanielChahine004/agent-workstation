"""Python's job_node and node_queue_order (~/opt/jobs/job.py at 72a736d) on a fixed corpus -> the file named by argv[1]; usage: gen_cluster_jobs.py OUT.json PATH/TO/job.py"""
import importlib.util, json, sys
spec = importlib.util.spec_from_file_location("job", sys.argv[2])   # the Python workstation's job.py, read only
job = importlib.util.module_from_spec(spec); spec.loader.exec_module(job)
cmds = ["ssh node1 python fit.py", "ssh -o BatchMode=yes node2 ./run.sh", "ssh -p 2222 -i ~/.ssh/k user@node3 nvidia-smi", "ssh -t node4",
 "/usr/bin/ssh -J gate1 node1 ls", "bash -c 'ssh node1 \"cd x && ./go\"'", "sh -lc 'ssh node3 true'", "zsh -ec \"ssh node4 x\"", "bash -c 'bash -c \"ssh node1 x\"'",
 "ssh -- node1 ls", "ssh -- -o node1", "ssh -4 -6 node1", "ssh -oBatchMode=yes node1", "ssh -l me node1", "ssh -W x:1 node1", "ssh - node1", "ssh -p", "ssh -o node1",
 "ssh root@node1", "ssh a@b@node1", "ssh node1@x",
 "python ssh_node1.py", "ssh gate1 ls", "ssh somewhere", "echo ssh node1", "scp a node1:b", "ssh", "", None, "ssh -o 'unterminated node1", "bash", "bash -c", "bash -x -c 'ssh node1'",
 "env ssh node1", "nohup ssh node1", "SSH node1", "ssh NODE1", "ssh node1.example.org", "ssh 'node1'", "ssh \"node3\" x", "/opt/bin/ssh/ node1", "ssh\tnode1", "ssh  node2  "]
out = {"job_node": [[c, job.job_node(c)] for c in cmds]}
def J(i, node="node1", state="waiting", after=(), sub=0, q=None):
    return {"id": i, "node": node, "state": state, "after": list(after), "submitted": sub, "queued_at": q}
cases = [
 [J("c", sub=3), J("a", sub=1), J("b", sub=2, q=0.5)],
 [J("late", sub=1, after=["early"]), J("early", sub=2), J("mid", sub=1.5)],
 [J("run", state="running"), J("w1", sub=2, after=["run"]), J("w0", sub=1)],
 [J("n1", node="node2", sub=5), J("c1", sub=9), J("h", state="held"), J("r", state="running"), J("pc", node=None)],
 [J("a", sub=1, q=0.0), J("b", sub=0.5), J("z", sub=1, q=0.0), J("y", sub=1, q=0.0)],
 [J("a", state="queued", sub=5), J("b", state="waiting", sub=5), J("c", node="node3", state="queued", sub=1), J("d", node="node4", sub=2, after=["c"])],
 [J("p", after=["q"], sub=1), J("q", after=["p"], sub=2)],
 [J("x", after=["y", "z"], sub=1), J("y", after=["z"], sub=2), J("z", sub=3), J("w", sub=0.1, after=["nobody"])],
 [{"id": "nosub", "node": "node1", "state": "waiting"}, {"id": "b", "node": "node1", "state": "queued", "submitted": 4, "queued_at": None}, {"id": "a", "node": "node1", "state": "queued", "submitted": None, "queued_at": 3}],
 [],
]
out["queue_order"] = [[c, job.node_queue_order(c)] for c in cases]
json.dump(out, open(sys.argv[1], "w"), indent=1)
print(len(out["job_node"]), len(out["queue_order"]))
