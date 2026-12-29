from claude_cases import *
case("A api-key placeholder", API)
case("A2 api-key, junk placeholder, traffic flag off", {"ANTHROPIC_API_KEY": "placeholder"}, quiet=True)
case("B oauth placeholder", OAT)
case("B2 oauth, junk placeholder, traffic flag off", {"CLAUDE_CODE_OAUTH_TOKEN": "placeholder"}, quiet=True)
case("C oauth placeholder, upstream 401", OAT, status=401)
