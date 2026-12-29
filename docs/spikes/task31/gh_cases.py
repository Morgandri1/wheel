import collections, json, os, subprocess, sys, tempfile, time
KIT = os.path.dirname(os.path.abspath(__file__))
tok = os.environ["GITHUB_TOKEN"]
COMMANDS = [["api", "rate_limit", "--jq", ".resources.core.limit"], ["api", "graphql", "-f", "query={rateLimit{limit}}"],
            ["repo", "view", "cli/cli", "--json", "name"], ["pr", "list", "-R", "cli/cli", "-L", "1", "--json", "number"],
            ["auth", "status"], ["api", "https://uploads.github.com/"],
            ["release", "download", "-R", "cli/cli", "-p", "*checksums.txt", "-D", "DL"]]
WRITE = [["pr", "create", "-R", "cli/cli", "--head", "nobody:nothing", "--base", "trunk", "-t", "spike", "-b", "spike"]]

ONLY = sys.argv[1:] == ["release"]
for mode, cmds in ((("forward", COMMANDS[-1:]),) if ONLY else (("capture", COMMANDS + WRITE), ("forward", COMMANDS))):
    d = tempfile.mkdtemp(prefix="gh-"); sock, log = d + "/s", d + "/log"
    p = subprocess.Popen([sys.executable, "-I", KIT + "/gh_proxy.py", mode, sock, log], stdin=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    if mode == "forward": p.stdin.write(tok + "\n"); p.stdin.flush()
    while not os.path.exists(sock): time.sleep(.05)
    env = {"PATH": os.environ["PATH"], "HOME": d, "GH_CONFIG_DIR": d + "/cfg", "GH_TOKEN": "ghp_placeholder000000000000000000000000",
           "GH_PROMPT_DISABLED": "1", "GH_NO_UPDATE_NOTIFIER": "1",
           # anything that ignores the socket hits a dead proxy and fails
           "HTTPS_PROXY": "http://127.0.0.1:9", "HTTP_PROXY": "http://127.0.0.1:9"}
    subprocess.run(["gh", "config", "set", "http_unix_socket", sock], env=env, check=True)
    print(f"== {mode}")
    for c in cmds:
        if os.path.exists(log): os.remove(log)
        r = subprocess.run(["gh"] + [a.replace("DL", d + "/dl") for a in c], env=env, cwd=d, capture_output=True, text=True, timeout=60)
        seen = collections.Counter(f"{e['method']} {e['host']}{e['path']} auth={e['auth']} -> {e['status']}" for e in map(json.loads, open(log) if os.path.exists(log) else []))
        out = "" if c[:2] == ["auth", "status"] else (r.stdout or r.stderr).strip().replace("\n", " ")[:110]
        print(f"  gh {' '.join(c[:4])}: exit {r.returncode} {out}")
        for k, v in seen.items(): print(f"      {v}x {k}")
    p.kill(); p.wait()
