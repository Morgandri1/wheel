#!/usr/bin/env python3
"""REL-version-consistency: Wheel ships one version (docs/plans/releases-and-flags.md §1.1).

Fails when
  * the root Cargo.toml has no `[workspace.package] version`, or it is not X.Y.Z;
  * any workspace crate does not take `version.workspace = true` (a pinned or missing version);
  * Cargo.lock records a workspace crate at another version (a bump without the lock);
  * a tag `vX.Y.Z` points at a commit whose workspace version is not X.Y.Z.

Tags are read from the local repository (`git tag -l 'v*'`), so a shallow CI checkout with no
tags checks the tree only. `--tag vX.Y.Z` checks that one tag and fails if it is absent, which is
what the tag-push job runs.
"""
import argparse
import glob
import os
import re
import subprocess
import sys
import tomllib

ROOT = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))
SEMVER = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
TAG = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")


def workspace_version(root_toml):
    """The workspace version, or an error string."""
    version = root_toml.get("workspace", {}).get("package", {}).get("version")
    if not isinstance(version, str):
        return None, "root Cargo.toml has no [workspace.package] version"
    if not SEMVER.match(version):
        return None, f"workspace version {version!r} is not X.Y.Z"
    return version, None


def member_manifests(root_dir, root_toml):
    paths = []
    for pattern in root_toml.get("workspace", {}).get("members", []):
        paths += glob.glob(os.path.join(root_dir, pattern, "Cargo.toml"))
    return sorted(set(paths))


def crate_problems(name, crate_toml):
    package = crate_toml.get("package")
    if package is None:
        return [f"{name}: no [package] table"]
    version = package.get("version")
    if version == {"workspace": True}:
        return []
    if version is None:
        return [f"{name}: no version; use `version.workspace = true`"]
    return [f"{name} ({package.get('name', '?')}): pins version {version!r}; use `version.workspace = true`"]


def lock_problems(lock_toml, crate_names, version):
    problems = []
    for package in lock_toml.get("package", []):
        if package.get("name") in crate_names and "source" not in package:
            if package.get("version") != version:
                problems.append(
                    f"Cargo.lock has {package['name']} {package.get('version')}, the workspace is {version}")
    return problems


def tag_problem(tag, root_toml_text):
    """None when `tag` names the version its commit carries."""
    m = TAG.match(tag)
    if not m:
        return f"tag {tag}: not vX.Y.Z"
    try:
        version, error = workspace_version(tomllib.loads(root_toml_text))
    except tomllib.TOMLDecodeError as e:
        return f"tag {tag}: Cargo.toml does not parse: {e}"
    if error:
        return f"tag {tag}: {error}"
    if version != tag[1:]:
        return f"tag {tag} points at a commit whose workspace version is {version}"
    return None


def git(*args):
    return subprocess.run(["git", "-C", ROOT, *args], capture_output=True, text=True)


def check_tags(only=None):
    if only is not None:
        tags = [only]
    else:
        listed = git("tag", "-l", "v*")
        tags = [t for t in listed.stdout.split() if t]
    problems = []
    for tag in tags:
        shown = git("show", f"{tag}^{{commit}}:Cargo.toml")
        if shown.returncode != 0:
            problems.append(f"tag {tag}: cannot read Cargo.toml at it ({shown.stderr.strip()})")
            continue
        problem = tag_problem(tag, shown.stdout)
        if problem:
            problems.append(problem)
    return tags, problems


def check_tree(root_dir=ROOT):
    with open(os.path.join(root_dir, "Cargo.toml"), "rb") as f:
        root_toml = tomllib.load(f)
    version, error = workspace_version(root_toml)
    if error:
        return None, [error]
    problems, names = [], set()
    manifests = member_manifests(root_dir, root_toml)
    if not manifests:
        problems.append("no workspace member manifests found")
    for path in manifests:
        with open(path, "rb") as f:
            crate = tomllib.load(f)
        names.add(crate.get("package", {}).get("name"))
        problems += crate_problems(os.path.relpath(path, root_dir), crate)
    lock_path = os.path.join(root_dir, "Cargo.lock")
    if os.path.exists(lock_path):
        with open(lock_path, "rb") as f:
            problems += lock_problems(tomllib.load(f), names, version)
    return version, problems


def selftest():
    cases = [
        ("crate inherits", crate_problems("c", {"package": {"name": "c", "version": {"workspace": True}}}), 0),
        ("crate pins", crate_problems("c", {"package": {"name": "c", "version": "0.1.0"}}), 1),
        ("crate pins the same value", crate_problems("c", {"package": {"name": "c", "version": "0.1.0"}}), 1),
        ("crate has no version", crate_problems("c", {"package": {"name": "c"}}), 1),
        ("lock matches", lock_problems({"package": [{"name": "c", "version": "0.2.0"}]}, {"c"}, "0.2.0"), 0),
        ("lock lags a bump", lock_problems({"package": [{"name": "c", "version": "0.1.0"}]}, {"c"}, "0.2.0"), 1),
        ("a registry crate of the same name is not ours",
         lock_problems({"package": [{"name": "c", "version": "9.9.9", "source": "registry+x"}]}, {"c"}, "0.2.0"), 0),
    ]
    ws = '[workspace.package]\nversion = "{}"\n'
    tag_cases = [
        ("tag matches", tag_problem("v0.2.0", ws.format("0.2.0")), False),
        ("tag ahead of the tree", tag_problem("v0.3.0", ws.format("0.2.0")), True),
        ("tag behind the tree", tag_problem("v0.2.0", ws.format("0.2.1")), True),
        ("tag not semver", tag_problem("v0.2", ws.format("0.2.0")), True),
        ("tag with a leading zero", tag_problem("v0.02.0", ws.format("0.2.0")), True),
        ("tag on a tree with no workspace version", tag_problem("v0.2.0", "[workspace]\n"), True),
    ]
    failed = 0
    for name, problems, want in cases:
        if len(problems) != want:
            print(f"SELFTEST FAIL {name}: {problems}, want {want} problem(s)")
            failed += 1
    for name, problem, want in tag_cases:
        if (problem is not None) != want:
            print(f"SELFTEST FAIL {name}: {problem!r}")
            failed += 1
    if not failed:
        print(f"REL-version-consistency selftest: {len(cases) + len(tag_cases)} cases ok")
    return 1 if failed else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--selftest", action="store_true")
    parser.add_argument("--tag", help="check exactly this tag (it must exist)")
    args = parser.parse_args()
    if args.selftest:
        return selftest()
    version, problems = check_tree()
    tags, tag_problems = check_tags(args.tag)
    problems += tag_problems
    for problem in problems:
        print(f"FAIL REL-version-consistency: {problem}")
    if problems:
        return 1
    print(f"REL-version-consistency: workspace {version}; every crate inherits it; "
          f"{len(tags)} tag(s) checked")
    return 0


if __name__ == "__main__":
    sys.exit(main())
