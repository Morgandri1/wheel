import json
import egress
from codex_cases import chatgpt_auth
F = "/usr/bin/codex-acp"
FAR, PAST = chatgpt_auth(4102444800), chatgpt_auth(1000)
marks = ["sk-placeholder", "rt-placeholder"]
for a in (FAR, PAST):
    t = json.loads(a)["tokens"]; marks += [t["access_token"].split(".")[1], t["id_token"].split(".")[1]]
egress.MARKS = ",".join(marks)
TOP = 'model = "gpt-5.5"\nmodel_provider = "wheel"\n'
PROVIDER = '[model_providers.wheel]\nname = "wheel"\nbase_url = "{base}/v1"\nwire_api = "responses"\nrequest_max_retries = 0\nstream_max_retries = 0\n'
OFF_TOP = 'check_for_update_on_startup = false\n'
OFF = ('[analytics]\nenabled = false\n[feedback]\nenabled = false\n[otel]\nexporter = "none"\nmetrics_exporter = "none"\n'
       '[features]\nplugins = false\napps = false\nremote_plugin = false\nplugin_sharing = false\ntool_suggest = false\n')
def files(chatgpt, off, auth=None):
    top = TOP + (OFF_TOP if off else "") + ('chatgpt_base_url = "{base}/backend-api"\n' if chatgpt else "")
    cfg = top + PROVIDER + ('requires_openai_auth = true\n' if chatgpt else 'env_key = "WHEEL_PLACEHOLDER"\n') + (OFF if off else "")
    return {"config.toml": cfg, **({"auth.json": auth or FAR} if chatgpt else {})}
env = lambda cfg, base: {"CODEX_HOME": cfg, "WHEEL_PLACEHOLDER": "sk-placeholder"}
for forced in (True, False):
    for chatgpt in (False, True):
        for off in (False, True):
            egress.run(f"codex {'chatgpt login' if chatgpt else 'api key'}, {'off switches' if off else 'defaults'}", F, env, files(chatgpt, off), forced, 45)
egress.run("codex chatgpt login EXPIRED, off switches", F, env, files(True, True, PAST), True, 20)
