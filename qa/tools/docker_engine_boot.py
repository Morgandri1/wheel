#!/usr/bin/env python3

# Copyright Morgan Metz
# Licensed under the PolyForm Noncommercial License 1.0.0.
# See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

"""BACK-docker-prod-image-boots: the PRODUCTION engine image boots the way docker.rs creates it.

Why this exists: the integration job once booted engines only from `wheel-engine:test`, which
started non-root, while the production image starts as root under docker.rs's cap_drop ALL. Every CI
job was green while the shipped image could not boot under the docker backend.

The container settings are READ FROM docker.rs, not restated here, so this check cannot drift
from what the host actually creates: cap_drop ALL and no-new-privileges must still be present
(else this fails and says so), and the container `user`, the `cap_add` list and, once docker.rs
gives the engine one, its uid block (`WHEEL_UID_BASE`/`WHEEL_UID_STRIDE`) are passed through. With
a block, a root start goes through `wheel-host engine-entry`, and after healthz the engine process
must hold the block's base uid and exactly SETUID|SETGID in CapEff, CapBnd and CapAmb.

A hosted engine never shares a uid, so docker.rs's production code naming WHEEL_ISOLATION (as a
literal or as `ENV_ISOLATION`), or the host's pass-through list `ENGINE_DISK_ENV` naming it, is a
failure. This is a source-level backstop; the authority is docker.rs's own test on the real
`env_for()` output.

    python3 qa/tools/docker_engine_boot.py [image]      # default wheel-engine:dev

Exit 0 when GET /healthz answers 200 within the deadline; 1 otherwise, with the container's
state and logs printed.
"""
import base64
import json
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


def without_test_items(src: str) -> str:
    """docker.rs with every `#[cfg(test)]` item (a module, fn or const) cut out by brace matching."""
    out, i = [], 0
    while (at := src.find("#[cfg(test)]", i)) != -1:
        out.append(src[i:at])
        body = re.search(r"[{;]", src[at + len("#[cfg(test)]"):])
        if body is None:
            return "".join(out)
        j = at + len("#[cfg(test)]") + body.start()
        if src[j] == "{":
            depth = 0
            while j < len(src):
                depth += {"{": 1, "}": -1}.get(src[j], 0)
                j += 1
                if depth == 0:
                    break
        else:
            j += 1
        i = j
    out.append(src[i:])
    return "".join(out)


def names_isolation(src: str) -> bool:
    return "WHEEL_ISOLATION" in src or re.search(r"\bENV_ISOLATION\b", src) is not None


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
    if names_isolation(without_test_items(src)):
        raise SystemExit("FAIL BACK-docker-prod-image-boots: docker.rs passes WHEEL_ISOLATION; a hosted engine never runs shared_uid.")
    passthrough = str_array_const(open(HOST_CONFIG_RS).read(), "ENGINE_DISK_ENV")
    if passthrough is None:
        if "engine_disk_env" in src:
            raise SystemExit(
                "FAIL BACK-docker-prod-image-boots: docker.rs passes the host's engine_disk_env through, but "
                "this check cannot read ENGINE_DISK_ENV (host/config.rs) as a list of string literals."
            )
        passthrough = []
    if any("ISOLATION" in key for key in passthrough):
        raise SystemExit("FAIL BACK-docker-prod-image-boots: the host passes WHEEL_ISOLATION through ENGINE_DISK_ENV.")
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


# CAP_SETGID is bit 6 and CAP_SETUID bit 7: a split engine keeps exactly these two.
SPLIT_ENGINE_CAPS = f"{(1 << 6) | (1 << 7):016x}"
PINNED_CAP_LINES = ("CapPrm", "CapEff", "CapBnd", "CapAmb", "CapInh")
ENGINE_STATUS = (
    'for p in /proc/[0-9]*; do '
    '[ "$(cat "$p/comm" 2>/dev/null)" = wheel-engine ] && { echo "pid ${p#/proc/}"; cat "$p/status"; }; '
    'done'
)


def split_engine_problems(status_text: str, container_env: list[str], block: tuple[int, int]) -> list[str]:
    """What is wrong with a split engine as /proc shows it; empty when it runs as its block's base uid
    and gid with no supplementary groups, holds exactly SETUID|SETGID in every capability set,
    runs with no_new_privs and a seccomp filter, and no WHEEL_ISOLATION is in the container's env.
    Mirrors host::engine_drop's own assertions on an exec'd engine."""
    problems = []
    pids = [l.split()[1] for l in status_text.splitlines() if l.startswith("pid ")]
    if len(pids) != 1:
        return [f"expected one wheel-engine process, found {len(pids)}"]
    fields = dict(l.split(":", 1) for l in status_text.splitlines() if ":" in l)
    for name in PINNED_CAP_LINES:
        got = fields.get(name, "").strip()
        if got != SPLIT_ENGINE_CAPS:
            problems.append(f"{name} {got or 'missing'}, want {SPLIT_ENGINE_CAPS} (SETUID|SETGID)")
    for name in ("Uid", "Gid"):
        ids = fields.get(name, "").split()
        if ids != [str(block[0])] * 4:
            problems.append(f"{name} {' '.join(ids) or 'missing'}, want {block[0]} four times (the block's engine id)")
    if "Groups" not in fields or fields["Groups"].strip():
        problems.append(f"Groups {fields.get('Groups', 'missing').strip()!r}, want none")
    for name, want in (("NoNewPrivs", "1"), ("Seccomp", "2")):
        got = fields.get(name, "").strip()
        if got != want:
            problems.append(f"{name} {got or 'missing'}, want {want}")
    filters = fields.get("Seccomp_filters", "").strip()
    if filters.isdigit() and int(filters) < 2:
        problems.append(f"Seccomp_filters {filters}, want at least 2 (docker's profile plus the engine's own)")
    if any(e.startswith("WHEEL_ISOLATION=") for e in container_env):
        problems.append("the container env carries WHEEL_ISOLATION")
    return problems


def seccomp_filters_seen(status_text: str) -> str:
    """How the PASS line reports the filter count, so a kernel that hides it shows as a skip."""
    for line in status_text.splitlines():
        if line.startswith("Seccomp_filters:"):
            return "Seccomp_filters " + line.split(":", 1)[1].strip()
    return "Seccomp_filters unchecked (kernel < 5.9)"


def check_split_engine(name: str, block: tuple[int, int]) -> tuple[list[str], str]:
    status = docker("exec", name, "sh", "-c", ENGINE_STATUS, check=False).stdout
    env = docker("inspect", "-f", "{{json .Config.Env}}", name, check=False).stdout
    return split_engine_problems(status, json.loads(env or "[]"), block), seccomp_filters_seen(status)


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
        filters = ""
        if ok and settings["block"]:
            problems, filters = check_split_engine(name, settings["block"])
            if problems:
                ok, detail = False, "split engine: " + "; ".join(problems)
        if ok:
            print(f"PASS BACK-docker-prod-image-boots: /healthz 200 in {time.monotonic() - started:.1f}s"
                  + (f"; engine uid {settings['block'][0]}, all Cap* sets {SPLIT_ENGINE_CAPS}, NoNewPrivs 1, Seccomp 2, {filters}" if settings["block"] else ""))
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
