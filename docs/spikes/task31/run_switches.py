from tok import *
SWITCHES = {"none": ("", ""), "check_for_update_on_startup=false": ("check_for_update_on_startup = false\n", ""),
    "features.plugins=false": ("", "[features]\nplugins = false\n"), "features.apps=false": ("", "[features]\napps = false\n"),
    "features.remote_plugin=false": ("", "[features]\nremote_plugin = false\n"), "analytics.enabled=false": ("", "[analytics]\nenabled = false\n"),
    "features.plugins+apps=false": ("", "[features]\nplugins = false\napps = false\n"),
    "plugins+apps+analytics off": ("", "[features]\nplugins = false\napps = false\n[analytics]\nenabled = false\n")}
for name, (top, tail) in SWITCHES.items():
    case(f"codex ChatGPT, {name}", CODEX, codex_env, chatgpt(TOKEN, jwt(CLAIMS), top, tail), show=False)
    case(f"codex API key, {name}", CODEX, codex_env, {"config.toml": top + TOP + PROVIDER + 'env_key = "WHEEL_PLACEHOLDER"\n' + tail}, show=False)
