"""Task 31: real codex-acp on a real ChatGPT backend, holding only a placeholder.

    wheel secret get <vault>/CODEX_AUTH_JSON | python3 -B run_codex_real.py

The real login is read from stdin and lives only in this process. The CLI gets
a fake auth.json; the proxy swaps in the real access token on two allowlisted
model paths and nowhere else. It never refreshes. Needs acp.py, conntrace and
ca.pem/ca.key/leaf.key beside it.
"""
import base64, collections, http.client, json, os, secrets, shutil, ssl, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import acp

KIT = os.path.dirname(os.path.abspath(__file__))
AUTH = json.load(sys.stdin)
TOKENS = AUTH["tokens"]
ACCESS, ACCOUNT = TOKENS["access_token"], TOKENS["account_id"]
claims = lambda jwt: json.loads(base64.urlsafe_b64decode(jwt.split(".")[1] + "=="))
EMAIL = claims(TOKENS["id_token"]).get("email") or ""
SECRET = [v for v in (ACCESS, ACCOUNT, TOKENS["refresh_token"], TOKENS["id_token"], EMAIL, TOKENS.get("login_owner_id")) if isinstance(v, str) and len(v) > 5]
PLACEHOLDER, FAKE_ACCOUNT = secrets.token_urlsafe(32), "acct-" + secrets.token_hex(8)
FORWARD = {("POST", "/backend-api/codex/responses"), ("GET", "/backend-api/codex/models")}
LOG, CERTS, LOCK = [], {}, threading.Lock()

def scrub(text):
    for value in SECRET: text = text.replace(value, "<REAL>")
    return text.replace(PLACEHOLDER, "<placeholder>").replace(FAKE_ACCOUNT, "<fake-account>")

def cert(host):
    with LOCK:
        if host not in CERTS:
            base = f"{KIT}/c{len(CERTS)}"
            open(base + ".ext", "w").write(f"subjectAltName=DNS:{host}\nextendedKeyUsage=serverAuth\n")
            for cmd in (["req", "-new", "-key", KIT + "/leaf.key", "-subj", "/CN=spike", "-out", base + ".csr"],
                        ["x509", "-req", "-in", base + ".csr", "-CA", KIT + "/ca.pem", "-CAkey", KIT + "/ca.key", "-set_serial", str(len(CERTS) + 2), "-days", "1", "-extfile", base + ".ext", "-out", base + ".pem"]):
                subprocess.run(["openssl", *cmd], check=True, capture_output=True)
            CERTS[host] = base + ".pem"
        return CERTS[host]

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    tunnel = None
    def log_message(self, *a): pass

    def reply(self, status, body=b"{}"):
        self.send_response(status)
        self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(body)))
        self.send_header("connection", "close"); self.end_headers()
        if self.command != "HEAD": self.wfile.write(body)
        self.close_connection = True

    def do_CONNECT(self):
        host = self.path.split(":")[0]
        LOG.append(("CONNECT", host))
        self.wfile.write(b"HTTP/1.1 200 Connection established\r\n\r\n"); self.wfile.flush()
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(cert(host), KIT + "/leaf.key")
        try: self.connection = ctx.wrap_socket(self.connection, server_side=True)
        except (OSError, ssl.SSLError): LOG.append(("TLS refused by client", host)); self.close_connection = True; return
        self.rfile, self.wfile = self.connection.makefile("rb"), self.connection.makefile("wb", 0)
        self.tunnel, self.close_connection = host, False

    def handle_one(self):
        body = self.rfile.read(int(self.headers.get("content-length") or 0))
        if self.headers.get("transfer-encoding", "").lower() == "chunked":
            parts = []
            while (size := int(self.rfile.readline().split(b";")[0], 16)):
                parts.append(self.rfile.read(size)); self.rfile.readline()
            self.rfile.readline(); body = b"".join(parts)
        path = self.path.split("?")[0]
        seen = " ".join(v for v in self.headers.values()) + self.path + body.decode("utf-8", "replace")
        carries = [n for n, v in (("placeholder", PLACEHOLDER), ("fake account id", FAKE_ACCOUNT)) if v in seen]
        if any(v in seen for v in SECRET): carries.append("REAL VALUE")
        what = f"{self.command} {scrub(path)} carries={'+'.join(carries) or 'nothing'}"
        if self.tunnel:
            LOG.append(("decoded " + self.tunnel, what + " -> 401")); return self.reply(401)
        sent = self.headers.get("authorization", "").removeprefix("Bearer ")
        if (self.command, path) not in FORWARD or sent != PLACEHOLDER:
            LOG.append(("to proxy", what + (" -> 404" if sent == PLACEHOLDER else " (no placeholder) -> 404"))); return self.reply(404)
        drop = ("authorization", "chatgpt-account-id", "host", "content-length", "transfer-encoding", "connection", "accept-encoding", "cookie")
        out = {k: v for k, v in self.headers.items() if k.lower() not in drop}
        out.update({"Authorization": "Bearer " + ACCESS, "ChatGPT-Account-Id": ACCOUNT, "Accept-Encoding": "identity"})
        up = http.client.HTTPSConnection("chatgpt.com", timeout=90)
        up.request(self.command, self.path, body=body or None, headers=out)
        res = up.getresponse()
        kind = (res.getheader("content-type") or "").split(";")[0]
        self.send_response(res.status)
        for k, v in res.getheaders():
            if k.lower() not in ("content-length", "transfer-encoding", "connection", "set-cookie"): self.send_header(k, v)
        self.send_header("connection", "close"); self.end_headers()
        size, head = 0, b""
        while (chunk := res.read1(65536)):
            size += len(chunk); head = head or chunk[:400]
            self.wfile.write(chunk); self.wfile.flush()
        self.close_connection = True
        note = "" if res.status < 300 else " error=" + scrub(head.decode("utf-8", "replace"))[:200]
        LOG.append(("to proxy", f"{what} -> FORWARDED {res.status} {kind} {size}B request-encoding={self.headers.get('content-encoding')}{note}"))

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = handle_one

class Server(ThreadingHTTPServer):
    daemon_threads = True
    def handle_error(self, request, client_address): LOG.append(("proxy error", type(sys.exc_info()[1]).__name__))

srv = Server(("127.0.0.1", 0), H)
threading.Thread(target=srv.serve_forever, daemon=True).start()
url = f"http://127.0.0.1:{srv.server_port}"

def b64(o): return base64.urlsafe_b64encode(json.dumps(o).encode()).decode().rstrip("=")
fake = b64({"alg": "none"}) + "." + b64({"exp": 4102444800, "email": "x@example.invalid", "https://api.openai.com/auth": {"chatgpt_account_id": FAKE_ACCOUNT, "chatgpt_plan_type": "plus"}}) + ".c2ln"
fake_auth = {"auth_mode": "chatgpt", "OPENAI_API_KEY": None, "last_refresh": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
             "tokens": {"id_token": fake, "access_token": PLACEHOLDER, "refresh_token": "rt-none", "account_id": FAKE_ACCOUNT}}
OFF = ('[analytics]\nenabled = false\n[feedback]\nenabled = false\n[otel]\nexporter = "none"\nmetrics_exporter = "none"\n'
       '[features]\nplugins = false\napps = false\nremote_plugin = false\nplugin_sharing = false\ntool_suggest = false\n')

def config(off):
    return (f'model_provider = "wheel"\nchatgpt_base_url = "{url}/backend-api"\n' + ('check_for_update_on_startup = false\n' if off else "")
            + f'[model_providers.wheel]\nname = "wheel"\nbase_url = "{url}/backend-api/codex"\nwire_api = "responses"\nrequires_openai_auth = true\nrequest_max_retries = 0\nstream_max_retries = 0\n'
            + (OFF if off else ""))

for name, off, decode in (("M2 switches, real network", True, False), ("defaults, real network", False, False), ("defaults, other HTTPS decoded", False, True)):
    LOG.clear()
    home = tempfile.mkdtemp(prefix="wheel-codex-home-")
    try:
        os.mkdir(home + "/cfg"); os.mkdir(home + "/work")
        open(home + "/cfg/config.toml", "w").write(config(off))
        with open(os.open(home + "/cfg/auth.json", os.O_WRONLY | os.O_CREAT, 0o600), "w") as f: json.dump(fake_auth, f)
        env = {"PATH": os.environ["PATH"], "HOME": home, "CODEX_HOME": home + "/cfg", "UV_USE_IO_URING": "0",
               "CODEX_REFRESH_TOKEN_URL_OVERRIDE": url + "/oauth/token"}
        if decode:
            env.update(HTTP_PROXY=url, HTTPS_PROXY=url, NO_PROXY="127.0.0.1,localhost")
            for k in ("NODE_EXTRA_CA_CERTS", "SSL_CERT_FILE", "CODEX_CA_CERTIFICATE", "GIT_SSL_CAINFO"): env[k] = KIT + "/ca.pem"
        trace = f"{KIT}/trace-{int(off)}{int(decode)}"
        r = acp.run("/usr/bin/codex-acp", env, home + "/work", linger=45, timeout=120,
                    prompt="Run the shell command `true`, then reply with the single word: ok", trace=(KIT + "/conntrace", trace))
        leaked = 0
        for root, _, files in os.walk(home):
            for n in files:
                try: blob = open(os.path.join(root, n), "rb").read()
                except OSError: continue
                leaked += any(v.encode() in blob for v in (ACCESS, ACCOUNT, TOKENS["refresh_token"]))
        print(f"== {name}: stop={r.get('stop')} exit={r.get('exit')} reply={scrub(r.get('text', ''))[:60]!r} error={scrub(json.dumps(r.get('error')))[:300]}")
        print("   files in CODEX_HOME tree holding a real value:", leaked)
        for (where, what), count in sorted(collections.Counter(LOG).items()): print(f"   {count}x [{where}] {what}")
        dns, net = collections.Counter(), collections.Counter()
        for line in open(trace) if os.path.exists(trace) else []:
            p = line.split()
            if p[0] == "DNS": dns[p[1] if len(p) > 1 else "?"] += 1
            elif p[0] != "IO_URING" and not p[1].startswith("127.") and p[1] not in ("::1", "0.0.0.0", "::", "::ffff:127.0.0.1") and p[2] != "53" and p[0] != "CONNECT-udp":
                net[f"{p[1]}:{p[2]}"] += 1
        print("   DNS:", dict(dns) or "none"); print("   non-loopback TCP:", dict(net) or "none", "| /proc sample:", r["remote_peers"] or "none", flush=True)
    finally:
        shutil.rmtree(home, ignore_errors=True)
        print("   CODEX_HOME deleted:", not os.path.exists(home), flush=True)
