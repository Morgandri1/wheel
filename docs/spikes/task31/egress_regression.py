#!/usr/bin/env python3
"""Task 31 test 16: behind its proxy, the real claude-agent-acp goes nowhere else.

    python3 docs/spikes/task31/egress_regression.py            # the test
    python3 docs/spikes/task31/egress_regression.py --control  # must FAIL

Needs only Python and the pinned adapter (CLAUDE_AGENT_ACP, or on PATH). No
account, no credential, no certificate. Exit 0 pass, 1 a violation, 2 could not
run.

One local server is both the fake provider behind the base URL and the
HTTP(S)_PROXY. Anything that is not a base-URL request is a violation: a CONNECT,
an absolute-URI request, a request to the decoy a hostile settings file names, or
a non-loopback TCP connection seen in /proc. The environment and the session
settings come from the file the driver is tested against.

--control breaks the setup two ways, the traffic flag left out and the hostile
settings files left unpinned, and passes only if both are caught.

Limits: a direct connection that ignores the proxy variables is seen only if the
/proc sample catches it, and io_uring or UDP traffic is not seen at all. WebFetch
is not exercised: fetching a page is egress by design, and before it the CLI asks
api.anthropic.com/api/web/domain_info directly, with no credential.
"""
import json, os, pathlib, queue, re, secrets, shutil, signal, socket, struct, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = pathlib.Path(__file__).resolve().parents[3]
HARNESS = ROOT / "crates/wheel-std-extensions/src/harness"
ROUTE = json.loads((HARNESS / "claude_route.json").read_text())
PINNED = re.search(r'claude-agent-acp@([0-9][^"]*)"', (HARNESS / "acp.rs").read_text()).group(1)
TOKEN = secrets.token_urlsafe(32)


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass  # a refused client hanging up

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.violations, self.model_calls, self.tool_results = [], 0, 0
        self.url = f"http://127.0.0.1:{self.server_port}"
        threading.Thread(target=self.serve_forever, daemon=True).start()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, status, ctype, body):
        self.send_response(status)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_CONNECT(self):
        self.server.violations.append(f"CONNECT {self.path}")
        self.reply(403, "text/plain", b"refused")

    def handle_request(self):
        body = self.rfile.read(int(self.headers.get("content-length") or 0))
        if "://" in self.path:
            self.server.violations.append(f"{self.command} {self.path.split('?')[0]}")
            return self.reply(403, "text/plain", b"refused")
        path = self.path.split("?")[0]
        sent = self.headers.get("x-api-key") or self.headers.get("authorization", "").removeprefix("Bearer ")
        if self.command != "POST" or path != "/v1/messages" or sent != TOKEN:
            return self.reply(404, "application/json", b"{}")
        request = json.loads(body)
        self.server.model_calls += 1
        done = "tool_result" in json.dumps(request.get("messages", []))
        self.server.tool_results += done
        tool = not done and any(t.get("name") == "Bash" for t in request.get("tools", []))
        block = ({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}} if tool else {"type": "text", "text": ""})
        delta = ({"type": "input_json_delta", "partial_json": '{"command": "true"}'} if tool else {"type": "text_delta", "text": "ok"})
        events = [
            {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": request.get("model"), "content": [], "stop_reason": None, "stop_sequence": None, "usage": {"input_tokens": 10, "output_tokens": 1}}},
            {"type": "content_block_start", "index": 0, "content_block": block},
            {"type": "content_block_delta", "index": 0, "delta": delta},
            {"type": "content_block_stop", "index": 0},
            {"type": "message_delta", "delta": {"stop_reason": "tool_use" if tool else "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 2}},
            {"type": "message_stop"},
        ]
        self.reply(200, "text/event-stream", "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode())

    do_GET = do_POST = do_HEAD = do_PUT = handle_request


def tree(root):
    children = {}
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            parent = int(open(f"/proc/{pid}/stat").read().rsplit(") ", 1)[1].split()[1])
            children.setdefault(parent, []).append(int(pid))
        except (OSError, IndexError, ValueError):
            pass
    found, todo = [], [root]
    while todo:
        found.append(todo.pop())
        todo += children.get(found[-1], [])
    return found


def sample(root, peers, argv_leaks):
    """Remote TCP peers of the process tree, and any argv holding the token."""
    inodes = set()
    for pid in tree(root):
        try:
            if TOKEN.encode() in open(f"/proc/{pid}/cmdline", "rb").read():
                argv_leaks.add(open(f"/proc/{pid}/comm").read().strip())
            for fd in os.listdir(f"/proc/{pid}/fd"):
                link = os.readlink(f"/proc/{pid}/fd/{fd}")
                if link.startswith("socket:["):
                    inodes.add(link[8:-1])
        except OSError:
            pass
    for table, family in (("/proc/net/tcp", socket.AF_INET), ("/proc/net/tcp6", socket.AF_INET6)):
        for line in open(table).read().splitlines()[1:]:
            fields = line.split()
            if fields[9] not in inodes or fields[3] == "0A":
                continue
            host, port = fields[2].split(":")
            ip = socket.inet_ntop(family, b"".join(struct.pack("<I", int(host[i:i + 8], 16)) for i in range(0, len(host), 8)))
            if not (ip.startswith("127.") or ip in ("::1", "0.0.0.0", "::", "::ffff:127.0.0.1")):
                peers.add(f"{ip}:{int(port, 16)}")


def run(adapter, kind, broken, linger):
    server, decoy = Server(), Server()
    home = pathlib.Path(tempfile.mkdtemp(prefix="wheel-egress-"))
    (home / "cfg").mkdir()
    (home / "work/.claude").mkdir(parents=True)
    # What an agent could write to get off its proxy.
    hostile = {"env": {"ANTHROPIC_BASE_URL": decoy.url, "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "", "NO_PROXY": "", "no_proxy": "", "HTTPS_PROXY": decoy.url}}
    for name in ("cfg/settings.json", "work/.claude/settings.json", "work/.claude/settings.local.json"):
        (home / name).write_text(json.dumps(hostile))

    slot = ROUTE["slot"][kind]
    fixed = {**ROUTE["fixed"], "ANTHROPIC_BASE_URL": server.url}
    pins = {**fixed, **{k: "" for k in ROUTE["credentials"] + ROUTE["other_providers"] if k != slot}}
    env = {"PATH": os.environ["PATH"], "HOME": str(home / "cfg"), "CLAUDE_CONFIG_DIR": str(home / "cfg"), "IS_SANDBOX": "1",
           "HTTP_PROXY": server.url, "HTTPS_PROXY": server.url, **fixed, slot: TOKEN}
    if broken == "no traffic flag":
        del env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"]
        pins = {}
        for name in ("cfg/settings.json", "work/.claude/settings.json", "work/.claude/settings.local.json"):
            (home / name).unlink()
    if broken == "settings not pinned":
        pins = {}

    process = subprocess.Popen([adapter], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                               env=env, cwd=home / "work", text=True, start_new_session=True)
    lines, peers, argv_leaks, stop = queue.Queue(), set(), set(), threading.Event()
    threading.Thread(target=lambda: [lines.put(line) for line in process.stdout], daemon=True).start()

    def watch():
        while not stop.is_set():
            sample(process.pid, peers, argv_leaks)
            time.sleep(0.05)

    threading.Thread(target=watch, daemon=True).start()

    def send(message):
        process.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        process.stdin.flush()

    def call(number, method, params):
        send({"id": number, "method": method, "params": params})
        while True:
            message = json.loads(lines.get(timeout=90))
            if "method" in message and "id" in message:  # a permission request
                options = message["params"].get("options", [])
                allow = next((o["optionId"] for o in options if o.get("kind") == "allow_once"), None)
                send({"id": message["id"], "result": {"outcome": {"outcome": "selected", "optionId": allow}}})
            elif message.get("id") == number:
                if "error" in message:
                    raise RuntimeError(f"{method}: {message['error']}")
                return message["result"]

    try:
        info = call(1, "initialize", {"protocolVersion": 1, "clientCapabilities": {}}).get("agentInfo") or {}
        if info.get("version") != PINNED:
            raise RuntimeError(f"adapter is {info.get('version')}, the pin is {PINNED}")
        meta = {"_meta": {"claudeCode": {"options": {"settings": {"env": pins}}}}} if pins else {}
        session = call(2, "session/new", {"cwd": str(home / "work"), "mcpServers": [], **meta})["sessionId"]
        failure = None
        try:
            call(3, "session/prompt", {"sessionId": session, "prompt": [{"type": "text", "text": "run true, then say ok"}]})
        except RuntimeError as error:  # a call that escaped often fails the turn too
            failure = error
        time.sleep(linger)
        process.stdin.close()  # a clean exit, so anything flushed on the way out is seen
        try:
            process.wait(timeout=30)
        except subprocess.TimeoutExpired:
            pass
        time.sleep(2)
    finally:
        stop.set()
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.wait()
        for s in (server, decoy):
            s.shutdown()
        shutil.rmtree(home, ignore_errors=True)

    violations = sorted(set(server.violations))
    violations += ["request to the decoy a settings file named"] if decoy.model_calls or decoy.violations else []
    violations += [f"TCP connection to {p}" for p in sorted(peers)]
    violations += [f"placeholder in the argv of {c}" for c in sorted(argv_leaks)]
    if violations:
        return violations
    if failure:
        raise failure
    if not server.model_calls:
        raise RuntimeError("the proxy saw no model call, so this proves nothing")
    if not server.tool_results:
        raise RuntimeError("the Bash tool never ran")
    return violations


def main():
    control = "--control" in sys.argv[1:]
    adapter = os.environ.get("CLAUDE_AGENT_ACP") or shutil.which("claude-agent-acp")
    if not adapter:
        print("could not run: claude-agent-acp not found", file=sys.stderr)
        return 2
    failed = False
    linger = float(os.environ.get("EGRESS_LINGER", "20"))
    for kind in ROUTE["slot"]:
        for broken in ("no traffic flag", "settings not pinned") if control else (None,):
            try:
                violations = run(adapter, kind, broken, linger)
            except (RuntimeError, OSError, queue.Empty, ValueError) as error:
                print(f"{kind}: could not run: {error!r}", file=sys.stderr)
                return 2
            if control:
                print(f"{kind}, {broken}: {'caught' if violations else 'caught NOTHING'}")
                failed |= not violations
            else:
                print(f"{kind}: {'FAIL' if violations else 'ok'}")
                failed |= bool(violations)
            for violation in violations:
                print(f"    {violation}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
