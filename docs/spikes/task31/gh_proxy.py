"""Throwaway: gh's http_unix_socket -> this -> GitHub. Read-only in forward mode.

capture: log and answer 404. forward: inject the token (stdin), pinned hosts,
GET/HEAD and GraphQL queries only. Never logs a credential.
"""
import hmac, http.client, json, os, socketserver, sys
PLACEHOLDER = os.environ.get("SPIKE_TOKEN", "")
from http.server import BaseHTTPRequestHandler
mode, sock, logf = sys.argv[1:4]
REAL = sys.stdin.readline().strip() if mode == "forward" else None
PINNED = ("api.github.com",)
NO_TOKEN = ("release-assets.githubusercontent.com",)  # signed URLs: relay, inject nothing

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def address_string(self): return "local"
    def handle_one(self):
        n = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(n) if n else b""
        host = self.headers.get("host", "")
        auth = self.headers.get("authorization", "")
        scheme, _, value = auth.partition(" ")
        shown = f"{scheme} <{'placeholder' if 'placeholder' in value else 'OTHER-VALUE'}>" if auth else "-"
        location = None
        known = not PLACEHOLDER or hmac.compare_digest(value.encode(), PLACEHOLDER.encode())
        entry = dict(exact=known, method=self.command, host=host, path=self.path.split("?")[0], auth=shown)
        read_only = self.command in ("GET", "HEAD") or (self.path == "/graphql" and not json.loads(body or b"{}").get("query", "").lstrip().startswith("mutation"))
        if mode == "forward" and (known and host in PINNED or not auth and host in NO_TOKEN) and read_only:
            out = {k: v for k, v in self.headers.items() if k.lower() not in ("authorization", "host", "content-length", "connection", "accept-encoding")}
            out["Accept-Encoding"] = "identity"
            if host in PINNED: out["Authorization"] = f"token {REAL}"
            up = http.client.HTTPSConnection(host, timeout=60)
            up.request(self.command, self.path, body=body or None, headers=out)
            res = up.getresponse(); data = res.read(); status, ctype = res.status, res.getheader("content-type", "")
            location = res.getheader("location")
        else:
            status, ctype, data = (401 if auth and not known else 403 if mode == "forward" else 404), "application/json", b'{"message":"canned refusal"}'
        entry["status"] = status
        open(logf, "a").write(json.dumps(entry) + "\n")
        self.send_response(status); self.send_header("content-type", ctype); self.send_header("content-length", str(len(data)))
        if location: self.send_header("location", location)
        self.send_header("connection", "close"); self.end_headers()
        if self.command != "HEAD": self.wfile.write(data)
        self.close_connection = True
    do_GET = do_POST = do_PATCH = do_PUT = do_DELETE = do_HEAD = handle_one

class U(socketserver.ThreadingUnixStreamServer): daemon_threads = True
U(sock, H).serve_forever()
