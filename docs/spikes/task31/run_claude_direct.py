import json
from claude_cases import *
case("A api-key, direct traffic intercepted", API, mitm=True)
case("B oauth, direct traffic intercepted", OAT, mitm=True)
creds = json.dumps({"claudeAiOauth": {"accessToken": "sk-ant-oat01-placeholder-access", "refreshToken": "sk-ant-ort01-placeholder-refresh",
        "expiresAt": 1000, "scopes": ["user:inference", "user:profile"], "subscriptionType": "max"}})
case("D native login file, expired token, intercepted", {}, mitm=True, files={".credentials.json": creds})
case("D2 native login file, far-future expiry, intercepted", {}, mitm=True, files={".credentials.json": creds.replace('"expiresAt": 1000', '"expiresAt": 4102444800000')})
case("D3 native login file, expired, traffic flag off", {}, mitm=True, quiet=True, files={".credentials.json": creds})
