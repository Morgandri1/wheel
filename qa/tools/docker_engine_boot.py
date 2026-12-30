#!/usr/bin/env python3

# Copyright Morgan Metz
# Licensed under the PolyForm Noncommercial License 1.0.0.
# See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

"""BACK-docker-prod-image-boots: the PRODUCTION engine image boots the way docker.rs creates it.

Why this exists: the integration job boots engines through docker.rs, but with
`wheel-engine:test`, whose Dockerfile ends `USER agent`. That container starts non-root, so
entrypoint.sh never reaches its root-only `setpriv` drop. The production image ends `USER root`,
and docker.rs drops every capability, so `setpriv` without CAP_SETUID fails and the engine never
starts. Every CI job was green while the shipped image could not boot under the docker backend.

The container settings are READ FROM docker.rs, not restated here, so this check cannot drift
from what the host actually creates: cap_drop ALL and no-new-privileges must still be present
(else this fails and says so), and the container `user`, the `cap_add` list and, once docker.rs
gives the engine one, its uid block (`WHEEL_UID_BASE`/`WHEEL_UID_STRIDE`) are passed through.
docker.rs passing `WHEEL_ISOLATION` outside its tests is a failure: a hosted engine never shares a uid.

    python3 qa/tools/docker_engine_boot.py [image]      # default wheel-engine:dev

Exit 0 when GET /healthz answers 200 within the deadline; 1 otherwise, with the container's
state and logs printed.
"""
import base64
import os
import re
import secrets
import subprocess
import sys
import time
import urllib.request
import uuid

ROOT = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))
DOCKER_RS = os.path.join(ROOT, "crates/wheel-engine/src/host/sandbox/docker.rs")
HOST_CONFIG_RS = os.path.join(ROOT, "crates/wheel-engine/src/host/config.rs")
DEADLINE_SECS = 10
ENGINE_PORT = 7000

USER_LITERAL = re.compile(r'\buser:\s*Some\(\s*"([^"]+)"')
USER_CONST = re.compile(r'\buser:\s*Some\(\s*([A-Z][A-Z0-9_]*)')


def u32_const(src: str, name: str) -> int | None:
    m = re.search(r"\bconst\s+" + re.escape(name) + r"\s*:\s*u32\s*=\s*([0-9_]+)\s*;", src)
    return int(m.group(1).replace("_", "")) if m else None


def str_array_const(src: str, name: str) -> list[str] | None:
    m = re.search(r"\bconst\s+" + re.escape(name) + r"\s*:\s*\[&(?:'static\s+)?str;\s*\d+\]\s*=\s*\[(.*?)\];", src, re.S)
    return re.findall(r'"([^"]+)"', m.group(1)) if m else None


def const_value(src: str, name: str) -> str | None:
    m = re.search(r"\bconst\s+" + re.escape(name) + r'\s*:\s*&(?:\'static\s+)?str\s*=\s*"([^"]+)"', src)
    return m.group(1) if m else None


def container_settings(src: str) -> dict:
    """What docker.rs's HostConfig/Config set, as docker-run arguments."""
    missing = []
    if not re.search(r'cap_drop:\s*Some\(\s*vec!\[\s*"ALL"', src):
        missing.append('cap_drop: Some(vec!["ALL"...])')
    if '"no-new-privileges"' not in src:
        missing.append('"no-new-privileges"')
    if missing:
        raise SystemExit(
            "FAIL BACK-docker-prod-image-boots: docker.rs no longer contains "
            + ", ".join(missing)
            + " — the container settings changed; update this check to mirror them."
        )
    user = None
    m = USER_LITERAL.search(src)
    if m:
        user = m.group(1)
    else:
        m = USER_CONST.search(src)
        if m:
            user = const_value(src, m.group(1))
            if user is None:
                raise SystemExit(
                    f"FAIL BACK-docker-prod-image-boots: docker.rs sets user from {m.group(1)}, "
                    "which this check cannot resolve to a string literal."
                )
    cap_add: list[str] = []
    m = re.search(r"\bcap_add:\s*Some\(\s*([A-Z][A-Z0-9_]*)\b", src)
    if m:
        caps = str_array_const(src, m.group(1))
        if caps is None:
            raise SystemExit(
                f"FAIL BACK-docker-prod-image-boots: docker.rs adds capabilities from {m.group(1)}, "
                "which this check cannot resolve to a list of string literals."
            )
        cap_add = caps
    elif re.search(r"\bcap_add:\s*Some\(", src):
        raise SystemExit("FAIL BACK-docker-prod-image-boots: docker.rs sets cap_add in a form this check cannot read.")
    block = None
    if "ENV_UID_BASE" in src:
        base = u32_const(src, "DOCKER_BLOCK_BASE")
        stride = u32_const(open(HOST_CONFIG_RS).read(), "UID_BLOCK")
        if base is None or stride is None:
            raise SystemExit(
                "FAIL BACK-docker-prod-image-boots: docker.rs gives the engine a uid block, but this check "
                "cannot read DOCKER_BLOCK_BASE (docker.rs) or UID_BLOCK (host/config.rs) as a u32 literal."
            )
        block = (base, stride)
    if "WHEEL_ISOLATION=" in src.split("#[cfg(test)]")[0]:
        raise SystemExit("FAIL BACK-docker-prod-image-boots: docker.rs passes WHEEL_ISOLATION; a hosted engine never runs shared_uid.")
    return {"user": user, "cap_add": cap_add, "block": block}


def docker(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(["docker", *args], capture_output=True, text=True, check=check)


def run_args(image: str, name: str, volume: str, settings: dict) -> list[str]:
    project = uuid.uuid4()
    env = {
        "WHEEL_PROJECT_ID": str(project),
        "WHEEL_ENGINE_SECRET": secrets.token_hex(32),
        "WHEEL_VAULT_KEY": base64.b64encode(secrets.token_bytes(32)).decode(),
        "WHEEL_HARNESS_AUTH": "api-key-only",
        "WHEEL_LISTEN": f"tcp://0.0.0.0:{ENGINE_PORT}",
        "WHEEL_DATA_DIR": "/data",
        "WHEEL_LOG": "json",
        "WHEEL_ROLE": "engine",
    }
    if settings.get("block"):
        base, stride = settings["block"]
        env["WHEEL_UID_BASE"] = str(base)
        env["WHEEL_UID_STRIDE"] = str(stride)
    args = [
        "run", "-d", "--name", name,
        "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges",
        "--memory", "1g", "--memory-swap", "1g", "--cpus", "1", "--pids-limit", "512",
        "-v", f"{volume}:/data",
        "-p", f"127.0.0.1::{ENGINE_PORT}",
    ]
    for cap in settings.get("cap_add", []):
        args += ["--cap-add", cap]
    if settings.get("user"):
        args += ["--user", settings["user"]]
    for k, v in env.items():
        args += ["-e", f"{k}={v}"]
    return args + [image]


def healthz_within(name: str, started: float) -> tuple[bool, str]:
    port = None
    last = "no answer"
    while time.monotonic() - started < DEADLINE_SECS:
        state = docker("inspect", "-f", "{{.State.Status}} {{.State.ExitCode}}", name, check=False).stdout.strip()
        if state.startswith("exited") or state.startswith("dead"):
            return False, f"container {state} before answering /healthz"
        if port is None:
            out = docker("port", name, f"{ENGINE_PORT}/tcp", check=False).stdout.strip()
            port = out.splitlines()[0].rsplit(":", 1)[-1] if out else None
        if port:
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=1) as r:
                    if r.status == 200:
                        return True, "200"
                    last = f"HTTP {r.status}"
            except Exception as e:  # connection refused while the engine starts
                last = repr(e)
        time.sleep(0.25)
    return False, f"no 200 from /healthz within {DEADLINE_SECS}s (last: {last})"


def main() -> int:
    image = sys.argv[1] if len(sys.argv) > 1 else "wheel-engine:dev"
    settings = container_settings(open(DOCKER_RS).read())
    tag = uuid.uuid4().hex[:12]
    name, volume = f"wheel-boot-check-{tag}", f"wheel-boot-check-{tag}-data"
    block = settings["block"]
    print(
        f"▸ {image}: cap_drop ALL, cap_add {settings['cap_add'] or 'none'}, no-new-privileges, "
        f"user={settings['user'] or '(image default)'}, "
        f"uid block={f'{block[0]}/{block[1]}' if block else 'none (pre-split)'}"
    )
    docker("volume", "create", volume)
    try:
        started = time.monotonic()
        created = docker(*run_args(image, name, volume, settings), check=False)
        if created.returncode != 0:
            print(f"FAIL BACK-docker-prod-image-boots: docker run failed: {created.stderr.strip()}")
            return 1
        ok, detail = healthz_within(name, started)
        if ok:
            print(f"PASS BACK-docker-prod-image-boots: /healthz 200 in {time.monotonic() - started:.1f}s")
            return 0
        print(f"FAIL BACK-docker-prod-image-boots: {detail}")
        print("---- container logs ----")
        logs = docker("logs", name, check=False)
        print((logs.stdout + logs.stderr)[-4000:])
        return 1
    finally:
        docker("rm", "-f", name, check=False)
        docker("volume", "rm", "-f", volume, check=False)


if __name__ == "__main__":
    sys.exit(main())
