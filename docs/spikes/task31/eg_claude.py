import json, sys
import egress
F = "/usr/bin/claude-agent-acp"
OAT = "sk-ant-oat01-placeholder-000000000000000000000000"
API = "sk-ant-api03-placeholder-000000000000000000000000"
CREDS = json.dumps({"claudeAiOauth": {"accessToken": "sk-ant-oat01-placeholder-access", "refreshToken": "sk-ant-ort01-placeholder-refresh",
    "expiresAt": 1000, "scopes": ["user:inference", "user:profile", "user:mcp_servers"], "subscriptionType": "max"}})
egress.MARKS = ",".join([OAT, API, "sk-ant-oat01-placeholder-access", "sk-ant-ort01-placeholder-refresh"])
QUIET = {"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1"}
def env(extra): return lambda cfg, base: {"CLAUDE_CONFIG_DIR": cfg, "ANTHROPIC_BASE_URL": base, **extra}
kinds = {"oauth-env": ({"CLAUDE_CODE_OAUTH_TOKEN": OAT}, {}), "api-key": ({"ANTHROPIC_API_KEY": API}, {}),
         "login-file": ({}, {".credentials.json": CREDS})}
SKIP = {"settings.json": json.dumps({"skipWebFetchPreflight": True})}
for forced in (True, False):
    for kind, (extra, files) in kinds.items():
        egress.run(f"claude {kind}, defaults", F, env(extra), files, forced, 45)
        egress.run(f"claude {kind}, traffic flag + skipWebFetchPreflight", F, env({**extra, **QUIET}), {**files, **SKIP}, forced, 45)
