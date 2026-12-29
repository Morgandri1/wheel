import json, os, glob
import egress
from eg_claude_cases import *
print("#### WebFetch with the traffic flag but WITHOUT skipWebFetchPreflight")
for forced in (True, False):
    egress.run("claude oauth-env, traffic flag only", F, env({"CLAUDE_CODE_OAUTH_TOKEN": OAT, **QUIET}), {}, forced, 15)
    newest = max(glob.glob(egress.KIT + "/eg-*"), key=os.path.getmtime)
    for line in sorted(set(open(newest + "/log.tools"))): 
        if "tool_reference" not in line and "Bash" not in line: print("   tool result:", line.strip()[:200])
print("#### hybrid: api.anthropic.com relayed to the real server, everything else intercepted")
os.environ["SPIKE_PASS"] = "api.anthropic.com,example.com"
for kind, (extra, files) in kinds.items():
    egress.run(f"claude {kind}, defaults, hybrid", F, env(extra), files, True, 60)
