"""Throwaway spike proxy (task 31 M0). Never logs a credential.

capture: answer with canned responses. forward: swap in the real credential
(read from stdin) and relay over TLS to one pinned host.
Also logs, and refuses, CONNECT / absolute-URI requests, so pointing
HTTPS_PROXY at it shows which other hosts a client tries to reach.
"""
import argparse, http.client, json, os, socket, socketserver, ssl, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ap = argparse.ArgumentParser()
ap.add_argument("--mode", choices=["capture", "forward"], default="capture")
ap.add_argument("--upstream", default="api.anthropic.com")
ap.add_argument("--scheme", default="Bearer", help="Authorization scheme to inject")
ap.add_argument("--secret", default="s3cretpath")
ap.add_argument("--log", required=True)
ap.add_argument("--port-file")
ap.add_argument("--unix", help="listen on a unix socket instead of TCP")
ap.add_argument("--status", type=int, default=200, help="capture mode: status for model calls")
ap.add_argument("--mitm", action="store_true", help="capture mode: terminate CONNECT with the spike certificate")
ap.add_argument("--direct-status", type=int, default=404, help="capture: status for intercepted (non base URL) calls")
args = ap.parse_args()
MARKS = [m for m in os.environ.get("SPIKE_MARKS", "").split(",") if m]
import gzip, hmac, subprocess, threading
TOKEN = os.environ.get("SPIKE_TOKEN", "")
def token_form(headers):
    """Which header carries the placeholder, byte for byte."""
    got = []
    for k, v in headers.items():
        if v == TOKEN: got.append(f"{k}: <token>")
        elif v == f"Bearer {TOKEN}": got.append(f"{k}: Bearer <token>")
        elif TOKEN and TOKEN in v: got.append(f"{k}: <token inside another value>")
    return got
CERTS = {}; LOCK = threading.Lock()
def cert(host):
    with LOCK:
        if host not in CERTS:
            base = f"{os.path.dirname(args.log)}/{len(CERTS)}"
            open(base + ".ext", "w").write(f"subjectAltName=DNS:{host}\nextendedKeyUsage=serverAuth\n")
            for cmd in (["req", "-new", "-key", KIT + "/leaf.key", "-subj", "/CN=spike", "-out", base + ".csr"],
                        ["x509", "-req", "-in", base + ".csr", "-CA", KIT + "/ca.pem", "-CAkey", KIT + "/ca.key", "-set_serial", str(len(CERTS) + 2), "-days", "1", "-extfile", base + ".ext", "-out", base + ".pem"]):
                subprocess.run(["openssl", *cmd], check=True, capture_output=True)
            CERTS[host] = base + ".pem"
        return CERTS[host]
KIT = os.path.dirname(os.path.abspath(__file__))
REAL = sys.stdin.readline().strip() if args.mode == "forward" else None

SECRETISH = ("authorization", "x-api-key", "cookie", "proxy-authorization")
SHOWN = ("anthropic-beta", "anthropic-version", "content-type", "user-agent", "openai-beta",
         "originator", "accept", "host", "x-app")

def mask(v):
    scheme, _, rest = v.partition(" ")
    if not rest: scheme, rest = "", v
    kind = "placeholder" if "placeholder" in rest.lower() else (
        "placeholder-jwt" if rest.startswith("eyJ") else "OTHER-VALUE")
    return f"{scheme} <{kind}, {len(rest)} chars>".strip()

def log(**entry):
    with open(args.log, "a") as f: f.write(json.dumps(entry) + "\n")

def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode()

def anthropic(model):
    return sse([
        {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": model, "content": [], "stop_reason": None, "stop_sequence": None, "usage": {"input_tokens": 10, "output_tokens": 1}}},
        {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "canned-ok"}},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 2}},
        {"type": "message_stop"}])

def responses(model):
    item = {"type": "message", "id": "m1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "canned-ok", "annotations": []}]}
    done = {"id": "resp_1", "object": "response", "status": "completed", "model": model, "output": [item], "usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 2, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 12}}
    return sse([
        {"type": "response.created", "response": {**done, "status": "in_progress", "output": []}},
        {"type": "response.output_item.added", "output_index": 0, "item": {**item, "content": []}},
        {"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "item_id": "m1", "delta": "canned-ok"},
        {"type": "response.output_item.done", "output_index": 0, "item": item},
        {"type": "response.completed", "response": done}])

def tool_turn(req):
    """Exercise Bash, then WebFetch (loading it first if it is deferred)."""
    offered = {t.get("name") for t in req.get("tools", [])}
    said = json.dumps(req.get("messages", []))
    if "Bash" not in offered: return None
    if '"name": "WebFetch"' in said: return None
    if "toolu_0" not in said:
        calls = [("Bash", {"command": "true"}), ("ToolSearch", {"query": "select:WebFetch,WebSearch"})]
    else:
        calls = [("WebFetch", {"url": "https://example.com/", "prompt": "title"})]
    calls = [(n, i) for n, i in calls if n in offered or n == "WebFetch"]
    log(tools_requested=[n for n, _ in calls])
    ev = [{"type": "message_start", "message": {"id": "msg_t", "type": "message", "role": "assistant", "model": req.get("model"), "content": [], "stop_reason": None, "stop_sequence": None, "usage": {"input_tokens": 10, "output_tokens": 1}}}]
    for i, (name, inp) in enumerate(calls):
        ev += [{"type": "content_block_start", "index": i, "content_block": {"type": "tool_use", "id": f"toolu_{len(said) % 9973 if calls[0][0] == 'WebFetch' else i}", "name": name, "input": {}}},
               {"type": "content_block_delta", "index": i, "delta": {"type": "input_json_delta", "partial_json": json.dumps(inp)}},
               {"type": "content_block_stop", "index": i}]
    return sse(ev + [{"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": None}, "usage": {"output_tokens": 5}}, {"type": "message_stop"}])

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def address_string(self): return "local"

    def relay(self):
        """Blind tunnel to the real host; nothing is read or logged."""
        host, port = self.path.rsplit(":", 1)
        up = socket.create_connection((host, int(port)), timeout=30)
        self.wfile.write(b"HTTP/1.1 200 Connection established\r\n\r\n"); self.wfile.flush()
        def pipe(a, b):
            try:
                while (chunk := a.recv(65536)): b.sendall(chunk)
            except OSError: pass
            finally:
                try: b.shutdown(socket.SHUT_WR)
                except OSError: pass
        t = threading.Thread(target=pipe, args=(up, self.connection), daemon=True); t.start()
        pipe(self.connection, up); t.join(30); up.close(); self.close_connection = True

    def reply(self, status, ctype, body):
        self.send_response(status)
        self.send_header("content-type", ctype); self.send_header("content-length", str(len(body)))
        self.send_header("connection", "close"); self.end_headers()
        if self.command != "HEAD": self.wfile.write(body)
        self.close_connection = True

    tunnel = None

    def do_CONNECT(self):
        log(egress="CONNECT", target=self.path)
        if not (args.mitm and args.mode == "capture"): return self.reply(403, "text/plain", b"refused")
        if self.path.split(":")[0] in os.environ.get("SPIKE_PASS", "").split(","): return self.relay()
        self.wfile.write(b"HTTP/1.1 200 Connection established\r\n\r\n"); self.wfile.flush()
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(cert(self.path.split(":")[0]), KIT + "/leaf.key")
        try: self.connection = ctx.wrap_socket(self.connection, server_side=True)
        except Exception as e: log(egress="TLS-failed", target=self.path); self.close_connection = True; return
        self.rfile, self.wfile = self.connection.makefile("rb"), self.connection.makefile("wb", 0)
        self.tunnel, self.close_connection = self.path.split(":")[0], False

    def handle_one(self):
        if "://" in self.path:
            log(egress=self.command, target=self.path.split("?")[0]); return self.reply(403, "text/plain", b"refused")
        n = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(n) if n else b""
        if self.headers.get("transfer-encoding", "").lower() == "chunked":
            parts = []
            while (size := int(self.rfile.readline().split(b";")[0], 16)):
                parts.append(self.rfile.read(size)); self.rfile.readline()
            self.rfile.readline(); body = b"".join(parts)
        prefix = f"/{args.secret}"
        path = self.path[len(prefix):] if self.path.startswith(prefix + "/") else self.path
        headers = {k.lower(): (mask(v) if k.lower() in SECRETISH else v if k.lower() in SHOWN else "…")
                   for k, v in self.headers.items()}
        try: parsed = json.loads(body)
        except Exception: parsed = {}
        model = parsed.get("model") if isinstance(parsed, dict) else None
        enc = self.headers.get("content-encoding", "")
        try: plain = gzip.decompress(body) if enc == "gzip" else body
        except Exception: plain = body
        where = [w for w, text in (("header", " ".join(v for k, v in self.headers.items())), ("query", self.path),
                 ("body", plain.decode("utf-8", "replace"))) if any(m in text for m in MARKS)]
        if enc and enc != "gzip" and body: where.append(f"body-not-inspected({enc})")
        entry = dict(method=self.command, path=path.replace(args.secret, "<secret>"), secret_ok=self.path.startswith(prefix + "/") or bool(args.unix),
                     headers=headers, model=model, stream=parsed.get("stream") if isinstance(parsed, dict) else None)
        if self.tunnel: entry["via"] = self.tunnel
        entry["credential_in"] = where
        entry["token_header"] = token_form(self.headers)
        for m in (parsed.get("messages", []) if isinstance(parsed, dict) else []):
            for b in (m.get("content") if isinstance(m.get("content"), list) else []):
                if b.get("type") == "tool_result":
                    with open(args.log + ".tools", "a") as f: f.write(json.dumps([b.get("is_error"), str(b.get("content"))[:160]]) + "\n")
        entry["path"] = entry["path"].split("?")[0]
        if args.mode == "forward": return self.forward(path, body, entry)
        log(**entry)
        if self.tunnel: return self.reply(args.direct_status, "application/json", b'{"error":{"type":"authentication_error","message":"placeholder"}}')
        if "count_tokens" in path: return self.reply(200, "application/json", b'{"input_tokens":10}')
        if self.command == "POST" and ("/messages" in path or "/responses" in path):
            if args.status != 200:
                return self.reply(args.status, "application/json", json.dumps({"type": "error", "error": {"type": "authentication_error", "message": "canned refusal"}}).encode())
            if "/messages" in path and (turn := tool_turn(parsed)): return self.reply(200, "text/event-stream", turn)
            return self.reply(200, "text/event-stream", (responses if "/responses" in path else anthropic)(model))
        self.reply(404, "application/json", b'{"error":{"message":"canned not found"}}')

    def valid(self):
        sent = self.headers.get("x-api-key") or self.headers.get("authorization", "").removeprefix("Bearer ")
        return not TOKEN or hmac.compare_digest(sent.encode(), TOKEN.encode())

    def forward(self, path, body, entry):
        if self.command != "POST" or path.split("?")[0] not in ("/v1/messages", "/v1/messages/count_tokens") or not self.valid():
            log(**entry, status=403); return self.reply(403, "text/plain", b"not allowed")
        out = {k: v for k, v in self.headers.items() if k.lower() not in
               ("authorization", "x-api-key", "host", "content-length", "transfer-encoding", "connection", "accept-encoding", "cookie")}
        out["Authorization"] = f"{args.scheme} {REAL}"
        out["Accept-Encoding"] = "identity"
        up = http.client.HTTPSConnection(args.upstream, timeout=90)
        up.request(self.command, path, body=body or None, headers=out)
        res = up.getresponse()
        self.send_response(res.status)
        for k, v in res.getheaders():
            if k.lower() not in ("content-length", "transfer-encoding", "connection", "set-cookie"): self.send_header(k, v)
        self.send_header("connection", "close"); self.end_headers()
        start, chunks, size, first = time.monotonic(), 0, 0, None
        while (chunk := res.read1(65536)):
            first = first if first is not None else round(time.monotonic() - start, 2)
            chunks += 1; size += len(chunk)
            if self.command != "HEAD": self.wfile.write(chunk); self.wfile.flush()
        self.close_connection = True
        log(**entry, status=res.status, response_type=res.getheader("content-type"), chunks=chunks, bytes=size,
            first_chunk_s=first, total_s=round(time.monotonic() - start, 2))

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = handle_one

if args.unix:
    class U(socketserver.ThreadingUnixStreamServer): daemon_threads = True
    srv = U(args.unix, H)
else:
    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    open(args.port_file, "w").write(str(srv.server_port))
srv.serve_forever()
