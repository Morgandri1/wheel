import egress
exec(open(egress.KIT + "/eg_codex.py").read().split("for forced in")[0])
over = lambda cfg, base: {**env(cfg, base), "CODEX_REFRESH_TOKEN_URL_OVERRIDE": base + "/oauth/token"}
egress.run("codex chatgpt EXPIRED, off switches + CODEX_REFRESH_TOKEN_URL_OVERRIDE", F, over, files(True, True, PAST), True, 15)
egress.run("codex chatgpt FAR-FUTURE, off switches + override", F, over, files(True, True, FAR), True, 15)
