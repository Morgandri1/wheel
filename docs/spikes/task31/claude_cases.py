import json, os, subprocess, sys, tempfile, time
import acp
KIT = os.path.dirname(os.path.abspath(__file__))

def proxy(mode="capture", secret_in=None, status=200, scheme="Bearer", upstream="api.anthropic.com", mitm=False):
    d = tempfile.mkdtemp(prefix="p-")
    p = subprocess.Popen([sys.executable, "-I", KIT + "/proxy.py", "--mode", mode, "--log", d + "/log", "--port-file", d + "/port",
                          "--status", str(status), "--scheme", scheme, "--upstream", upstream] + (["--mitm"] if mitm else []), stderr=subprocess.DEVNULL if mode == "forward" else None, stdin=subprocess.PIPE, text=True)
    if secret_in: p.stdin.write(secret_in + "\n"); p.stdin.flush()
    while not (os.path.exists(d + "/port") and open(d + "/port").read()): time.sleep(.05)
    return p, int(open(d + "/port").read()), d

def summarise(d):
    rows, egress = {}, set()
    for line in open(d + "/log") if os.path.exists(d + "/log") else []:
        e = json.loads(line)
        if "egress" in e: egress.add(f"{e['egress']} {e['target']}"); continue
        h = e["headers"]
        key = f"{'DIRECT to ' + e['via'] + ' ' if 'via' in e else ''}{e['method']} {e['path']} auth={h.get('authorization', h.get('Authorization','-'))} x-api-key={h.get('x-api-key','-')}"
        if "status" in e: key += f" -> {e['status']} {e.get('response_type', 'refused by allowlist')} chunks={e.get('chunks')}"
        rows.setdefault(key, [0, h.get("anthropic-beta"), e.get("first_chunk_s"), e.get("total_s"), e.get("model")])[0] += 1
    for k, v in rows.items(): print(f"    {v[0]}x {k}  model={v[4]} t={v[2]}/{v[3]}\n        beta={v[1]}")
    print("    other destinations via HTTP(S)_PROXY:", sorted(egress) or "none")

def case(name, env_extra, mode="capture", quiet=False, secret_in=None, status=200, files=None, proxied=True, mitm=False, prompt=None):
    px, port, d = proxy(mode, secret_in, status, mitm=mitm)
    home = tempfile.mkdtemp(prefix="h-")
    for x in ("cfg", "work"): os.mkdir(f"{home}/{x}")
    for n, c in (files or {}).items(): open(f"{home}/cfg/{n}", "w").write(c)
    env = {"PATH": os.environ["PATH"], "HOME": home, "CLAUDE_CONFIG_DIR": home + "/cfg", "IS_SANDBOX": "1",
           "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{port}/s3cretpath", **env_extra}
    if proxied: env.update(HTTP_PROXY=f"http://127.0.0.1:{port}", HTTPS_PROXY=f"http://127.0.0.1:{port}", NO_PROXY="127.0.0.1,localhost")
    if mitm: env["NODE_EXTRA_CA_CERTS"] = KIT + "/ca.pem"
    if quiet: env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"] = "1"
    r = acp.run("/usr/bin/claude-agent-acp", env, home + "/work", linger=6, **({"prompt": prompt} if prompt else {}))
    if prompt: print(f"    agent_message_chunks={r['chunks']} spread={r['spread_s']}s")
    px.kill(); px.wait()
    print(f"== {name}: stop={r.get('stop')} text={r['text']!r} error={json.dumps(r.get('error'))[:300] if r.get('error') else None}")
    print("    non-loopback TCP peers:", r["remote_peers"] or "none")
    summarise(d)
    creds = f"{home}/cfg/.credentials.json"
    if files and os.path.exists(creds): print("    credentials file changed:", open(creds).read() != files[".credentials.json"])

API = {"ANTHROPIC_API_KEY": "sk-ant-api03-placeholder-000000000000000000000000"}
OAT = {"CLAUDE_CODE_OAUTH_TOKEN": "sk-ant-oat01-placeholder-000000000000000000000000"}
