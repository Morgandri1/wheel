"""The placeholder is an opaque 256-bit token: does each CLI send it unchanged?"""
import base64, json, os, secrets, subprocess, sys, tempfile, time
import acp
KIT = os.path.dirname(os.path.abspath(__file__))
TOKEN = secrets.token_urlsafe(32)

def b64(o): return base64.urlsafe_b64encode(json.dumps(o).encode()).decode().rstrip("=")
def jwt(claims, sig="c2ln"): return f"{b64({'alg':'RS256','typ':'JWT'})}.{b64(claims)}.{sig}"
CLAIMS = {"exp": 4102444800, "email": "placeholder@example.invalid",
          "https://api.openai.com/auth": {"chatgpt_account_id": "acct-placeholder", "chatgpt_plan_type": "plus"}}

def proxy(mode="capture", real=None, forced=True):
    d = tempfile.mkdtemp(prefix="p-", dir=KIT)
    p = subprocess.Popen([sys.executable, "-I", KIT + "/proxy.py", "--mode", mode, "--log", d + "/log", "--port-file", d + "/port",
                          "--direct-status", "401"] + (["--mitm"] if mode == "capture" else []), stdin=subprocess.PIPE, text=True,
                         env={**os.environ, "SPIKE_TOKEN": TOKEN, "SPIKE_MARKS": TOKEN}, stderr=subprocess.DEVNULL if real else None)
    if real: p.stdin.write(real + "\n"); p.stdin.flush()
    while not (os.path.exists(d + "/port") and open(d + "/port").read()): time.sleep(.05)
    return p, int(open(d + "/port").read()), d

def leaks(home, creds):
    """Files under the CLI's home that hold the token, other than where we put it."""
    found = []
    for root, _, files in os.walk(home):
        for f in files:
            path = os.path.join(root, f)
            try: data = open(path, "rb").read()
            except OSError: continue
            if f not in creds and (TOKEN.encode() in data or TOKEN[-20:].encode() in data):
                found.append(path.replace(home + "/", "") + (" (whole)" if TOKEN.encode() in data else " (last 20 chars)"))
    return found

def case(name, binary, env_of, files=None, mode="capture", real=None, forced=True, show=True):
    px, port, d = proxy(mode, real)
    home = tempfile.mkdtemp(prefix="h-", dir=KIT)
    for x in ("cfg", "work"): os.mkdir(f"{home}/{x}")
    base = f"http://127.0.0.1:{port}"   # no secret in the path
    for n, c in (files or {}).items(): open(f"{home}/cfg/{n}", "w").write(c.replace("{base}", base))
    env = {"PATH": os.environ["PATH"], "HOME": home, "IS_SANDBOX": "1", **env_of(home + "/cfg", base)}
    if forced:
        env.update(HTTP_PROXY=base, HTTPS_PROXY=base, NO_PROXY="127.0.0.1,localhost", NODE_EXTRA_CA_CERTS=KIT + "/ca.pem",
                   SSL_CERT_FILE=KIT + "/ca.pem", CODEX_CA_CERTIFICATE=KIT + "/ca.pem")
    r = acp.run(binary, env, home + "/work", linger=8, timeout=60)
    px.kill(); px.wait()
    rows, other = {}, {}
    for line in open(d + "/log") if os.path.exists(d + "/log") else []:
        e = json.loads(line)
        if "headers" not in e: continue
        e["path"] = e["path"].split("?")[0]
        if "via" in e: k = f"{e['via']}{e['path']}"; other[k] = other.get(k, False) or bool(e["token_header"])
        else:
            k = f"{e['method']} {e['path']} {e['token_header'] or 'no token'}" + (f" -> {e['status']}" if "status" in e else "")
            rows[k] = rows.get(k, 0) + 1
    err = json.dumps(r.get("error"))[:110] if r.get("error") else None
    print(f"== {name}: stop={r.get('stop')} reply={r['text'][:30]!r} error={err}")
    if show:
        for k, v in sorted(rows.items()): print(f"   {v}x {k}")
    else: print("   base paths:", sorted({k.split(" [")[0].split(" no token")[0] for k in rows}))
    if other: print("   other hosts (True = the token went there):", other)
    found = leaks(home, set(files or {}))
    if TOKEN in open(home + "/work/adapter.err", errors="replace").read(): found.append("adapter stderr")
    if TOKEN in r["text"] or TOKEN in json.dumps(r.get("error")): found.append("reply or error text")
    print("   token written or echoed elsewhere:", found or "no")

CLAUDE, CODEX = "/usr/bin/claude-agent-acp", "/usr/bin/codex-acp"
QUIET = {"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1"}
def claude(var, quiet=True): return lambda cfg, base: {"CLAUDE_CONFIG_DIR": cfg, "ANTHROPIC_BASE_URL": base, var: TOKEN, **(QUIET if quiet else {})}
PROVIDER = '[model_providers.wheel]\nname = "wheel"\nbase_url = "{base}/v1"\nwire_api = "responses"\nrequest_max_retries = 0\nstream_max_retries = 0\n'
TOP = 'model = "gpt-5.5"\nmodel_provider = "wheel"\n'
codex_env = lambda cfg, base: {"CODEX_HOME": cfg, "WHEEL_PLACEHOLDER": TOKEN, "CODEX_REFRESH_TOKEN_URL_OVERRIDE": base + "/oauth/token"}
APIKEY = {"config.toml": TOP + PROVIDER + 'env_key = "WHEEL_PLACEHOLDER"\n'}
def chatgpt(access, ident, top_extra="", tail=""):
    cfg = TOP + 'chatgpt_base_url = "{base}/backend-api"\n' + top_extra + PROVIDER + "requires_openai_auth = true\n" + tail
    auth = {"auth_mode": "chatgpt", "OPENAI_API_KEY": None, "last_refresh": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "tokens": {"id_token": ident, "access_token": access, "refresh_token": "rt-placeholder", "account_id": "acct-placeholder"}}
    return {"config.toml": cfg, "auth.json": json.dumps(auth)}
