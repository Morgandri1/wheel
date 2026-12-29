#!/usr/bin/env python3
"""REL-testing-feature-dev-only: wheel-core's `testing` feature reaches tests only.

`testing` exposes flags::testing::{with_flags, for_each_state}, which build a FlagSet without going
through resolve(), so a production build with it could gate on a set nobody resolved. It may be
enabled only from [dev-dependencies] (any target), never from:
  * [dependencies], [build-dependencies] or their [target.*] forms, in any member;
  * [workspace.dependencies] (every member that inherits it would get it);
  * any [features] entry of another crate (`wheel-core/testing`, `wheel-core?/testing`, or a renamed
    dependency's `<alias>/testing`);
  * a feature of wheel-core itself (`default`, `full`, … listing `testing`).
"""
import glob
import os
import re
import sys
import tomllib

ROOT = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))
CRATE = "wheel-core"
FEATURE = "testing"
DEV_TABLES = {"dev-dependencies"}
DEP_TABLES = {"dependencies", "build-dependencies", "dev-dependencies"}


def wheel_core_aliases(deps):
    """Keys in a dependency table that refer to wheel-core (directly or renamed)."""
    aliases = {}
    for key, spec in (deps or {}).items():
        package = spec.get("package", key) if isinstance(spec, dict) else key
        if package == CRATE:
            aliases[key] = spec
    return aliases


def enables_testing(spec):
    return isinstance(spec, dict) and FEATURE in (spec.get("features") or [])


def dependency_tables(manifest):
    """(table label, table) for every dependency table, including [target.*] ones."""
    for table in DEP_TABLES:
        if table in manifest:
            yield table, manifest[table]
    for target, body in (manifest.get("target") or {}).items():
        for table in DEP_TABLES:
            if table in body:
                yield f"target.{target}.{table}", body[table]


def problems_in(name, manifest):
    problems, aliases = [], set()
    for label, deps in dependency_tables(manifest):
        for key, spec in wheel_core_aliases(deps).items():
            aliases.add(key)
            dev = label.split(".")[-1] in DEV_TABLES
            if enables_testing(spec) and not dev:
                problems.append(f"{name}: [{label}] {key} enables `{FEATURE}`; only [dev-dependencies] may")
    workspace_deps = (manifest.get("workspace") or {}).get("dependencies") or {}
    for key, spec in wheel_core_aliases(workspace_deps).items():
        if enables_testing(spec):
            problems.append(f"{name}: [workspace.dependencies] {key} enables `{FEATURE}` for every member")
    own = (manifest.get("package") or {}).get("name") == CRATE
    for feature, members in (manifest.get("features") or {}).items():
        for item in members:
            if own and item == FEATURE:
                problems.append(f"{name}: feature `{feature}` of {CRATE} turns on `{FEATURE}`")
            for alias in aliases | {CRATE}:
                if item in (f"{alias}/{FEATURE}", f"{alias}?/{FEATURE}"):
                    problems.append(f"{name}: feature `{feature}` turns on {item}")
    return problems


def manifests(root):
    with open(os.path.join(root, "Cargo.toml"), "rb") as f:
        workspace = tomllib.load(f)
    paths = [os.path.join(root, "Cargo.toml")]
    for pattern in (workspace.get("workspace") or {}).get("members", []):
        paths += glob.glob(os.path.join(root, pattern, "Cargo.toml"))
    return sorted(set(paths))


SHIPPING_CARGO = re.compile(
    r"\b(?:cargo\s+(?:\+\S+\s+)?(?:auditable\s+)?(?:build|b|install|run|r|rustc|zigbuild|chef\s+cook)"
    r"|cross\s+(?:\+\S+\s+)?(?:build|b|install|run|r|rustc))\b")
FEATURE_FLAG = re.compile(
    r"(?:--all-features\b|(?:--features|-F)(?:=|\s+)"
    r"(?:\"[^\"]*\btesting\b[^\"]*\"|'[^']*\btesting\b[^']*'|[^\s\"']*\btesting\b))")
BUILD_SCRIPT_PATHS = ("docker", "infra", ".github", "Makefile", "qa")
BUILD_SCRIPT_SUFFIXES = (".sh", ".yml", ".yaml", ".toml", ".mk", "Makefile", "Dockerfile")


def logical_lines(text):
    """Lines with shell/Make/Dockerfile backslash continuations joined, numbered by their first line."""
    start, parts = None, []
    for n, line in enumerate(text.splitlines(), 1):
        start = start or n
        if line.rstrip().endswith("\\"):
            parts.append(line.rstrip()[:-1])
            continue
        yield start, " ".join(parts + [line])
        start, parts = None, []
    if parts:
        yield start, " ".join(parts)


def problems_in_script(name, text):
    """A cargo command that ships a binary must not turn features on wholesale or name `testing`:
    the command line reaches the feature no manifest check can see."""
    return [f"{name}:{n}: a shipping cargo command enables every feature or `{FEATURE}`: {line.strip()}"
            for n, line in logical_lines(text)
            if SHIPPING_CARGO.search(line) and FEATURE_FLAG.search(line)]


def build_scripts(root):
    for top in BUILD_SCRIPT_PATHS:
        path = os.path.join(root, top)
        if os.path.isfile(path):
            yield path
        for dirpath, _, files in os.walk(path):
            for f in files:
                if f.endswith(BUILD_SCRIPT_SUFFIXES) or f.startswith("Dockerfile"):
                    yield os.path.join(dirpath, f)


def selftest():
    core_ok = {"package": {"name": CRATE}, "features": {"default": [], "full": ["derived"], FEATURE: []},
               "dev-dependencies": {CRATE: {"path": ".", "features": ["full", FEATURE]}}}
    user_ok = {"package": {"name": "wheel-engine"}, "dependencies": {CRATE: {"path": "../wheel-core"}},
               "dev-dependencies": {CRATE: {"path": "../wheel-core", "features": [FEATURE]}}}
    cases = [
        ("wheel-core's own dev self-dependency", core_ok, 0),
        ("a user enabling it in dev-dependencies", user_ok, 0),
        ("enabled from [dependencies]",
         {"dependencies": {CRATE: {"path": "x", "features": [FEATURE]}}}, 1),
        ("enabled from [build-dependencies]",
         {"build-dependencies": {CRATE: {"path": "x", "features": [FEATURE]}}}, 1),
        ("enabled from a target's [dependencies]",
         {"target": {"cfg(unix)": {"dependencies": {CRATE: {"path": "x", "features": [FEATURE]}}}}}, 1),
        ("enabled from a target's [dev-dependencies]",
         {"target": {"cfg(unix)": {"dev-dependencies": {CRATE: {"path": "x", "features": [FEATURE]}}}}}, 0),
        ("a renamed dependency", {"dependencies": {"core": {"package": CRATE, "features": [FEATURE]}}}, 1),
        ("[workspace.dependencies]", {"workspace": {"dependencies": {CRATE: {"path": "x", "features": [FEATURE]}}}}, 1),
        ("wheel-core's default feature", {"package": {"name": CRATE}, "features": {"default": [FEATURE]}}, 1),
        ("wheel-core's full feature", {"package": {"name": CRATE}, "features": {"full": ["derived", FEATURE]}}, 1),
        ("another crate's feature", {"features": {"extra": [f"{CRATE}/{FEATURE}"]}}, 1),
        ("another crate's weak feature", {"features": {"extra": [f"{CRATE}?/{FEATURE}"]}}, 1),
        ("a renamed dependency's feature",
         {"dependencies": {"core": {"package": CRATE}}, "features": {"extra": [f"core/{FEATURE}"]}}, 1),
        ("a different crate's `testing`", {"features": {"extra": ["other/testing"]},
                                           "dependencies": {"other": {"path": "x", "features": [FEATURE]}}}, 0),
    ]
    script_cases = [
        ("cargo test --all-features is not shipping", "cargo test -p wheel-core --all-features", 0),
        ("cargo clippy --all-features is not shipping", "cargo clippy --workspace --all-features", 0),
        ("cargo build --all-features", "RUN cargo build --release --all-features", 1),
        ("cargo install with -F testing", "cargo install --path crates/wheeld -F wheel-core/testing", 1),
        ("--features=testing on a toolchain build", "cargo +stable build --features=wheel-core/testing", 1),
        ("a continued line", "cargo build --release \\\n    --all-features", 1),
        ("cargo chef cook", "RUN cargo chef cook --release --all-features --recipe-path r.json", 1),
        ("an unrelated feature", "cargo build --release --features otel", 0),
        ("a word containing testing", "cargo build --features attestingly", 0),
        ("a quoted space-separated list", 'cargo build --features "otel wheel-core/testing"', 1),
        ("a single-quoted list", "cargo build -F 'otel testing'", 1),
        ("a quoted list without it", 'cargo build --features "otel metrics"', 0),
        ("the cargo b alias", "cargo b --release --all-features", 1),
        ("cargo auditable build", "cargo auditable build --release --all-features", 1),
        ("cross build", "cross build --target x --features wheel-core/testing", 1),
        ("cargo bench is not shipping", "cargo bench --all-features", 0),
    ]
    failed = 0
    for name, text, want in script_cases:
        got = problems_in_script("x", text)
        if len(got) != want:
            print(f"SELFTEST FAIL {name}: {got}, want {want} problem(s)")
            failed += 1
    for name, manifest, want in cases:
        got = problems_in("Cargo.toml", manifest)
        if len(got) != want:
            print(f"SELFTEST FAIL {name}: {got}, want {want} problem(s)")
            failed += 1
    if not failed:
        print(f"REL-testing-feature-dev-only selftest: {len(cases) + len(script_cases)} cases ok")
    return 1 if failed else 0


def main():
    if sys.argv[1:] == ["--selftest"]:
        return selftest()
    problems, paths = [], manifests(ROOT)
    for path in paths:
        with open(path, "rb") as f:
            problems += problems_in(os.path.relpath(path, ROOT), tomllib.load(f))
    scripts = sorted(set(build_scripts(ROOT)))
    for path in scripts:
        with open(path, encoding="utf-8", errors="replace") as f:
            problems += problems_in_script(os.path.relpath(path, ROOT), f.read())
    for problem in problems:
        print(f"FAIL REL-testing-feature-dev-only: {problem}")
    if problems:
        return 1
    print(f"REL-testing-feature-dev-only: {CRATE}/{FEATURE} reaches dev-dependencies only "
          f"({len(paths)} manifests, {len(scripts)} build scripts)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
