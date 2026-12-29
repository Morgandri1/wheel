import subprocess
from claude_cases import *
tok = subprocess.run(["wheel", "secret", "get", "secrets/CLAUDE_CODE_OAUTH_TOKEN"], capture_output=True, text=True).stdout.strip()
assert tok.startswith("sk-ant-oat") and "\n" not in tok, "unexpected secret format (value not shown)"
case("E REAL oauth via proxy, harness holds placeholder (direct calls refused)", OAT, mode="forward", secret_in=tok)
case("E2 REAL, traffic flag off", OAT, mode="forward", secret_in=tok, quiet=True)
case("F REAL, harness in api-key mode, proxy injects the oauth bearer", API, mode="forward", secret_in=tok, quiet=True)
