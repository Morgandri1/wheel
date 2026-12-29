import base64, json, os, sys, tempfile, time
import acp
from claude_cases import KIT, proxy, summarise

def jwt(claims):
    enc = lambda o: base64.urlsafe_b64encode(json.dumps(o).encode()).decode().rstrip("=")
    return f"{enc({'alg':'RS256','typ':'JWT'})}.{enc(claims)}.{enc({'s':'placeholder'})}"

def chatgpt_auth(exp):
    claims = {"exp": exp, "email": "placeholder@example.invalid",
              "https://api.openai.com/auth": {"chatgpt_account_id": "acct-placeholder", "chatgpt_plan_type": "plus"}}
    return json.dumps({"auth_mode": "chatgpt", "OPENAI_API_KEY": None, "last_refresh": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                       "tokens": {"id_token": jwt(claims), "access_token": jwt(claims), "refresh_token": "rt-placeholder", "account_id": "acct-placeholder"}})

def case(name, config, env_extra=None, auth=None, status=200):
    px, port, d = proxy("capture", status=status, mitm=True)
    home = tempfile.mkdtemp(prefix="cx-")
    for x in ("cfg", "work"): os.mkdir(f"{home}/{x}")
    base = f"http://127.0.0.1:{port}/s3cretpath"
    open(f"{home}/cfg/config.toml", "w").write(config.format(base=base))
    if auth: open(f"{home}/cfg/auth.json", "w").write(auth)
    p = f"http://127.0.0.1:{port}"
    env = {"PATH": os.environ["PATH"], "HOME": home, "CODEX_HOME": home + "/cfg", "IS_SANDBOX": "1", "HTTP_PROXY": p, "HTTPS_PROXY": p,
           "NO_PROXY": "127.0.0.1,localhost", "SSL_CERT_FILE": KIT + "/ca.pem", "CODEX_CA_CERTIFICATE": KIT + "/ca.pem", **(env_extra or {})}
    r = acp.run("/usr/bin/codex-acp", env, home + "/work", linger=6, timeout=60)
    px.kill(); px.wait()
    print(f"== {name}: stop={r.get('stop')} text={r['text'][:80]!r} error={json.dumps(r.get('error'))[:250] if r.get('error') else None}")
    print("    non-loopback TCP peers:", r["remote_peers"] or "none")
    summarise(d)
    if auth: print("    auth.json changed:", open(f"{home}/cfg/auth.json").read() != auth)

CUSTOM = 'model = "gpt-5.5"\nmodel_provider = "wheel"\n[model_providers.wheel]\nname = "wheel"\nbase_url = "{base}/v1"\nwire_api = "responses"\nrequest_max_retries = 0\nstream_max_retries = 0\n'
