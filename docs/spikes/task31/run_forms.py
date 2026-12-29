from tok import *
case("claude API key, opaque token", CLAUDE, claude("ANTHROPIC_API_KEY"))
case("claude OAuth, opaque token (no sk-ant prefix)", CLAUDE, claude("CLAUDE_CODE_OAUTH_TOKEN"))
case("claude OAuth, opaque token, traffic flag OFF", CLAUDE, claude("CLAUDE_CODE_OAUTH_TOKEN", quiet=False))
case("claude API key, opaque token, traffic flag OFF", CLAUDE, claude("ANTHROPIC_API_KEY", quiet=False))
case("codex API key (env_key), opaque token", CODEX, codex_env, APIKEY)
case("codex ChatGPT: opaque access token, unsigned fake JWT id_token", CODEX, codex_env, chatgpt(TOKEN, jwt(CLAIMS)), show=True)
case("codex ChatGPT: opaque access AND id token", CODEX, codex_env, chatgpt(TOKEN, TOKEN))
case("codex ChatGPT: access token is a fake JWT whose signature part is the token", CODEX, codex_env, chatgpt(jwt(CLAIMS, TOKEN), jwt(CLAIMS)))
