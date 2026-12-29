import subprocess, tok
from tok import *
real = subprocess.run(["wheel", "secret", "get", "secrets/CLAUDE_CODE_OAUTH_TOKEN"], capture_output=True, text=True).stdout.strip()
assert real.startswith("sk-ant-oat"), "unexpected format (value not shown)"
orig = tok.acp.run
def shown(*a, **k):
    r = orig(*a, **k); print("   full reply:", repr(r["text"][:200]), "| non-loopback peers:", r["remote_peers"] or "none"); return r
tok.acp.run = shown
skip = {"settings.json": '{"skipWebFetchPreflight": true}'}
case("REAL claude OAuth: opaque placeholder, no path, traffic flag + skip preflight", CLAUDE, claude("CLAUDE_CODE_OAUTH_TOKEN"), skip, mode="forward", real=real, forced=False)
