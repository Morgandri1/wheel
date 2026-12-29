from codex_cases import *
case("K1 custom provider, env_key API key", CUSTOM + 'env_key = "WHEEL_PLACEHOLDER"\n', {"WHEEL_PLACEHOLDER": "sk-placeholder"})
case("K2 built-in openai provider, openai_base_url, API key login", 'model = "gpt-5.5"\nopenai_base_url = "{base}/v1"\n',
     auth=json.dumps({"auth_mode": "apikey", "OPENAI_API_KEY": "sk-placeholder"}))
case("K3 custom provider, requires_openai_auth, ChatGPT login", CUSTOM + 'requires_openai_auth = true\n', auth=chatgpt_auth(4102444800))
case("K4 built-in provider, openai_base_url + chatgpt_base_url, ChatGPT login",
     'model = "gpt-5.5"\nopenai_base_url = "{base}/backend-api/codex"\nchatgpt_base_url = "{base}/backend-api"\n', auth=chatgpt_auth(4102444800))
BOTH = 'chatgpt_base_url = "{base}/backend-api"\n' + CUSTOM + 'requires_openai_auth = true\n'
case("K5 custom provider (requires_openai_auth) + chatgpt_base_url, ChatGPT login", BOTH, auth=chatgpt_auth(4102444800))
case("K6 same, expired tokens", BOTH, auth=chatgpt_auth(1000))
case("K7 same, upstream 401", BOTH, auth=chatgpt_auth(4102444800), status=401)
junk = json.dumps({"auth_mode": "chatgpt", "OPENAI_API_KEY": None, "tokens": {"id_token": "placeholder", "access_token": "placeholder", "refresh_token": "placeholder"}})
case("K8 same, non-JWT placeholder tokens", BOTH, auth=junk)
