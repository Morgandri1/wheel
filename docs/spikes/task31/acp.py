"""Drive one turn of an ACP adapter; record remote TCP peers of its process tree."""
import json, os, queue, signal, socket, struct, subprocess, sys, threading, time

def tree(root):
    kids = {}
    for p in os.listdir("/proc"):
        if p.isdigit():
            try: kids.setdefault(int(open(f"/proc/{p}/stat").read().rsplit(") ", 1)[1].split()[1]), []).append(int(p))
            except Exception: pass
    out, todo = [], [root]
    while todo:
        x = todo.pop(); out.append(x); todo += kids.get(x, [])
    return out

def peers(pids):
    inodes = set()
    for p in pids:
        try:
            for fd in os.listdir(f"/proc/{p}/fd"):
                l = os.readlink(f"/proc/{p}/fd/{fd}")
                if l.startswith("socket:["): inodes.add(l[8:-1])
        except Exception: pass
    found = set()
    for f, v6 in (("/proc/net/tcp", False), ("/proc/net/tcp6", True)):
        for line in open(f).read().splitlines()[1:]:
            c = line.split()
            if c[9] not in inodes or c[3] == "0A": continue
            h, port = c[2].split(":")
            raw = b"".join(struct.pack("<I", int(h[i:i+8], 16)) for i in range(0, len(h), 8))
            ip = socket.inet_ntop(socket.AF_INET6 if v6 else socket.AF_INET, raw)
            if not (ip.startswith("127.") or ip in ("::1", "0.0.0.0", "::", "::ffff:127.0.0.1")):
                found.add(f"{ip}:{int(port, 16)}")
    return found

def run(binary, env, cwd, linger=4, timeout=90, prompt="Reply with the single word: ok", trace=None):
    err = open(cwd + "/adapter.err", "a")
    p = subprocess.Popen(([trace[0], trace[1]] if trace else []) + [binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err, env=env, cwd=cwd, text=True, start_new_session=True)
    q, seen, stop = queue.Queue(), set(), threading.Event()
    threading.Thread(target=lambda: [q.put(l) for l in p.stdout], daemon=True).start()
    def watch():
        while not stop.is_set():
            seen.update(peers(tree(p.pid))); time.sleep(0.05)
    threading.Thread(target=watch, daemon=True).start()
    n, text, times = [0], [], []
    def call(method, params):
        n[0] += 1
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n[0], "method": method, "params": params}) + "\n"); p.stdin.flush()
        while True:
            m = json.loads(q.get(timeout=timeout))
            u = m.get("params", {}).get("update", {})
            if u.get("sessionUpdate") == "agent_message_chunk":
                text.append(u["content"].get("text", "")); times.append(time.monotonic())
            if "method" in m and "id" in m:
                opts = m.get("params", {}).get("options", [])
                allow = next((o["optionId"] for o in opts if o.get("kind") == "allow_once"), None)
                reply = {"result": {"outcome": {"outcome": "selected", "optionId": allow}}} if allow else {"error": {"code": -32601, "message": "no"}}
                p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], **reply}) + "\n"); p.stdin.flush()
                continue
            if m.get("id") == n[0] and "method" not in m:
                return m
    result = {}
    try:
        call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        new = call("session/new", {"cwd": cwd, "mcpServers": []})
        if "error" in new: result["error"] = new["error"]
        else:
            r = call("session/prompt", {"sessionId": new["result"]["sessionId"], "prompt": [{"type": "text", "text": prompt}]})
            if "error" in r: result["error"] = r["error"]
            else: result["stop"] = r["result"]["stopReason"]
        time.sleep(linger)
        # A clean exit, so anything flushed on the way out is captured too.
        p.stdin.close()
        try: p.wait(timeout=30); result["exit"] = "clean"
        except subprocess.TimeoutExpired: result["exit"] = "killed"
        time.sleep(3)
    except queue.Empty:
        result["error"] = "timeout"
    finally:
        stop.set()
        try: os.killpg(p.pid, signal.SIGKILL)
        except ProcessLookupError: pass
        p.wait()
    result["text"] = "".join(text)[:200]
    result["remote_peers"] = sorted(seen)
    result["chunks"] = len(times); result["spread_s"] = round(times[-1] - times[0], 2) if times else 0
    return result
