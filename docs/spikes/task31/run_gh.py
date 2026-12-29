import json, os, secrets, subprocess, sys, tempfile, time
KIT = os.path.dirname(os.path.abspath(__file__))
run_dir = os.path.dirname(os.environ["WHEEL_TOKEN_FILE"])   # this node's own run dir
sock = run_dir + "/gh.sock"
assert not os.path.exists(sock)
placeholder = secrets.token_urlsafe(32)
d = tempfile.mkdtemp(prefix="gh-", dir=KIT); log = d + "/log"
os.umask(0o077)
p = subprocess.Popen([sys.executable, "-I", KIT + "/gh_proxy.py", "forward", sock, log], stdin=subprocess.PIPE, text=True,
                     env={**os.environ, "SPIKE_TOKEN": placeholder}, stderr=subprocess.DEVNULL)
try:
    p.stdin.write(os.environ["GITHUB_TOKEN"] + "\n"); p.stdin.flush()
    for _ in range(100):
        if os.path.exists(sock): break
        time.sleep(.05)
    print("socket path bytes:", len(sock), "mode:", oct(os.stat(sock).st_mode & 0o777))
    for label, token in (("right placeholder", placeholder), ("wrong placeholder", secrets.token_urlsafe(32))):
        env = {"PATH": os.environ["PATH"], "HOME": d, "GH_CONFIG_DIR": d + "/cfg-" + label[0], "GH_TOKEN": token, "GH_PROMPT_DISABLED": "1",
               "GH_NO_UPDATE_NOTIFIER": "1", "HTTPS_PROXY": "http://127.0.0.1:9", "HTTP_PROXY": "http://127.0.0.1:9"}
        subprocess.run(["gh", "config", "set", "http_unix_socket", sock], env=env, check=True)
        for c in (["api", "rate_limit", "--jq", ".resources.core.limit"], ["pr", "list", "-R", "cli/cli", "-L", "1", "--json", "number"],
                  ["release", "download", "-R", "cli/cli", "-p", "*checksums.txt", "-D", d + "/dl-" + label[0]]):
            if os.path.exists(log): os.remove(log)
            r = subprocess.run(["gh", *c], env=env, cwd=d, capture_output=True, text=True, timeout=60)
            seen = [f"{e['method']} {e['host']} exact={e['exact']} auth={e['auth'] != '-'} -> {e['status']}" for e in map(json.loads, open(log))] if os.path.exists(log) else []
            print(f"{label}: gh {c[0]} {c[1]} exit={r.returncode} {(r.stdout or r.stderr).strip()[:60]!r}\n    " + "\n    ".join(seen))
    hits = [os.path.join(a, f) for a, _, fs in os.walk(d) for f in fs if placeholder.encode() in open(os.path.join(a, f), "rb").read()]
    print("placeholder written to disk by gh:", hits or "no")
finally:
    p.kill(); p.wait()
    if os.path.exists(sock): os.remove(sock)
