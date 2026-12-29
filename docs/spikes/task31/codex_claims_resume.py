"""Task 31: which fake id_token claims codex needs, resume, and refresh. No credential.

    python3 -B codex_claims_resume.py

A local server stands in for the ChatGPT backend and the token endpoint.
"""
import base64, json, os, queue, secrets, shutil, signal, subprocess, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOKEN, LOG, MODE = secrets.token_urlsafe(32), [], {"reject": 0}

def sse(events): return "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode()

class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def reply(self, status, body=b"{}", kind="application/json"):
        self.send_response(status); self.send_header("content-type", kind); self.send_header("content-length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_GET(self): self.reply(404)
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length") or 0))
        path = self.path.split("?")[0]
        if path == "/oauth/token":
            LOG.append(("refresh", b"rt-placeholder" in body))
            return self.reply(200, json.dumps({"id_token": MODE["id"], "access_token": TOKEN, "refresh_token": "rt-placeholder"}).encode())
        if not path.endswith("/responses"): return self.reply(404)
        ours = self.headers.get("authorization") == "Bearer " + TOKEN
        LOG.append(("model", ours, self.headers.get("chatgpt-account-id"), b"first-turn-marker" in body, b"second-turn" in body))
        if MODE["reject"]:
            MODE["reject"] -= 1
            return self.reply(401)
        item = {"type": "message", "id": "m1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "canned-ok", "annotations": []}]}
        done = {"id": "resp_1", "object": "response", "status": "completed", "model": "m", "output": [item], "usage": {"input_tokens": 1, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 1, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 2}}
        self.reply(200, sse([{"type": "response.created", "response": {**done, "status": "in_progress", "output": []}},
            {"type": "response.output_item.added", "output_index": 0, "item": {**item, "content": []}},
            {"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "item_id": "m1", "delta": "canned-ok"},
            {"type": "response.output_item.done", "output_index": 0, "item": item},
            {"type": "response.completed", "response": done}]), "text/event-stream")

srv = ThreadingHTTPServer(("127.0.0.1", 0), H); srv.daemon_threads = True
threading.Thread(target=srv.serve_forever, daemon=True).start()
URL = f"http://127.0.0.1:{srv.server_port}"

def b64(o): return base64.urlsafe_b64encode(json.dumps(o).encode()).decode().rstrip("=")
AUTHK = "https://api.openai.com/auth"
FULL = {"exp": 4102444800, "email": "x@example.invalid", AUTHK: {"chatgpt_account_id": "acct-claim", "chatgpt_plan_type": "plus"}}

def turn(home, text, session=None):
    """One adapter process: a new or loaded session and one prompt."""
    env = {"PATH": os.environ["PATH"], "HOME": home, "CODEX_HOME": home + "/cfg", "CODEX_REFRESH_TOKEN_URL_OVERRIDE": URL + "/oauth/token"}
    p = subprocess.Popen(["/usr/bin/codex-acp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, cwd=home + "/work", text=True, start_new_session=True)
    q = queue.Queue(); threading.Thread(target=lambda: [q.put(l) for l in p.stdout], daemon=True).start()
    said, n = [], [0]
    def call(method, params):
        n[0] += 1
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n[0], "method": method, "params": params}) + "\n"); p.stdin.flush()
        while True:
            m = json.loads(q.get(timeout=45))
            u = m.get("params", {}).get("update", {})
            if u.get("sessionUpdate") == "agent_message_chunk": said.append(u["content"].get("text", ""))
            if m.get("id") == n[0] and "method" not in m:
                if "error" in m: raise RuntimeError(m["error"].get("message"))
                return m["result"]
    try:
        call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        params = {"cwd": home + "/work", "mcpServers": []}
        if session:
            said.clear(); call("session/load", {**params, "sessionId": session}); said.clear()
        else:
            session = call("session/new", params)["sessionId"]
        call("session/prompt", {"sessionId": session, "prompt": [{"type": "text", "text": text}]})
        p.stdin.close()
        try: p.wait(timeout=20)
        except subprocess.TimeoutExpired: pass
        return session, "".join(said)
    finally:
        try: os.killpg(p.pid, signal.SIGKILL)
        except ProcessLookupError: pass
        p.wait()

def home_for(claims, account_field=True, access=None):
    home = tempfile.mkdtemp(prefix="cx-", dir="."); home = os.path.abspath(home); os.chmod(home, 0o700)
    os.mkdir(home + "/cfg"); os.mkdir(home + "/work")
    MODE["id"] = b64({"alg": "none"}) + "." + b64(claims) + ".c2ln"
    tokens = {"id_token": MODE["id"], "access_token": access or TOKEN, "refresh_token": "rt-placeholder", **({"account_id": "acct-field"} if account_field else {})}
    open(home + "/cfg/auth.json", "w").write(json.dumps({"auth_mode": "chatgpt", "OPENAI_API_KEY": None, "last_refresh": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "tokens": tokens}))
    open(home + "/cfg/config.toml", "w").write(f'model = "gpt-5.5"\nmodel_provider = "wheel"\nchatgpt_base_url = "{URL}/backend-api"\ncheck_for_update_on_startup = false\n'
        f'[model_providers.wheel]\nname = "wheel"\nbase_url = "{URL}/backend-api/codex"\nwire_api = "responses"\nrequires_openai_auth = true\nrequest_max_retries = 0\nstream_max_retries = 0\n'
        '[analytics]\nenabled = false\n[features]\nplugins = false\napps = false\nremote_plugin = false\n')
    return home

def without(*path):
    c = json.loads(json.dumps(FULL))
    d = c
    for k in path[:-1]: d = d[k]
    del d[path[-1]]
    return c

def attempt(label, claims, account_field=True, reject=0, resume=False, access=None):
    LOG.clear(); home = home_for(claims, account_field, access); MODE["reject"] = reject
    try:
        session, text = turn(home, "first-turn-marker: say ok")
        result = f"ok={text == 'canned-ok'}"
        if resume:
            _, text = turn(home, "second-turn: say ok", session)
            result += f", resumed ok={text == 'canned-ok'}"
    except (RuntimeError, queue.Empty) as e:
        result = f"FAILED {str(e)[:80]!r}"
    models = [e for e in LOG if e[0] == "model"]
    print(f"{label}: {result}; model calls={len(models)} placeholder={[m[1] for m in models]} account-id={sorted({str(m[2]) for m in models})}"
          f" history={[(m[3], m[4]) for m in models] if resume else '-'} refreshes={sum(e[0] == 'refresh' for e in LOG)}", flush=True)
    shutil.rmtree(home, ignore_errors=True)

attempt("all claims", FULL)
for label, claims in (("no exp", without("exp")), ("no email", without("email")), ("no plan_type", without(AUTHK, "chatgpt_plan_type")),
                      ("no claim account_id", without(AUTHK, "chatgpt_account_id")), ("no auth block", without(AUTHK)), ("empty payload", {})):
    attempt(label, claims)
attempt("no tokens.account_id field", FULL, account_field=False)
attempt("neither account id", without(AUTHK, "chatgpt_account_id"), account_field=False)
attempt("resume in a new process", FULL, resume=True)
attempt("expired JWT as access_token", FULL, access=b64({"alg": "none"}) + "." + b64({"exp": 1000}) + ".c2ln")
attempt("expired id_token claim", {**FULL, "exp": 1000})
attempt("upstream 401 once, refresh answered", FULL, reject=1)
attempt("upstream 401 every time, refresh answered", FULL, reject=1000)
