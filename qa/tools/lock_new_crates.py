#!/usr/bin/env python3

# Copyright Morgan Metz
# Licensed under the PolyForm Noncommercial License 1.0.0.
# See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

"""SUPPLY-new-crates: list every crate a change adds to Cargo.lock, so review sees each one.

A new transitive crate arrives silently in a lockfile diff of hundreds of lines. This prints the
packages present at HEAD and absent at the base (name, version, source), and the same for
version changes, as plain lines and, in CI, as a step summary table. It never fails the build:
judging a crate is the reviewer's job; making sure the reviewer sees it is this script's.

  python3 qa/tools/lock_new_crates.py <base-ref> [<head-ref>]   # head defaults to the worktree
  python3 qa/tools/lock_new_crates.py --selftest
"""
import os
import re
import subprocess
import sys

PACKAGE = re.compile(r'^\[\[package\]\]\s*$')
FIELD = re.compile(r'^(name|version|source)\s*=\s*"([^"]*)"\s*$')


def packages(lock_text):
    """{(name, version): source} for every [[package]] in a Cargo.lock."""
    found, current = {}, None
    for line in lock_text.splitlines() + ["[[package]]"]:
        if PACKAGE.match(line):
            if current and "name" in current and "version" in current:
                found[(current["name"], current["version"])] = current.get("source", "path")
            current = {}
        elif current is not None:
            m = FIELD.match(line)
            if m:
                current[m.group(1)] = m.group(2)
    return found


def diff(base, head):
    """(added, changed): added = new names; changed = names present before at other versions."""
    base_names = {}
    for (name, version) in base:
        base_names.setdefault(name, set()).add(version)
    added, changed = [], []
    for (name, version), source in sorted(head.items()):
        if (name, version) in base:
            continue
        if name in base_names:
            changed.append((name, ",".join(sorted(base_names[name])), version, source))
        else:
            added.append((name, version, source))
    return added, changed


def lock_at(ref):
    if ref is None:
        with open("Cargo.lock") as f:
            return f.read()
    out = subprocess.run(["git", "show", f"{ref}:Cargo.lock"], capture_output=True, text=True)
    return out.stdout if out.returncode == 0 else ""


def render(added, changed):
    lines = []
    for name, version, source in added:
        lines.append(f"NEW      {name} {version}  ({source})")
    for name, old, new, source in changed:
        lines.append(f"VERSION  {name} {old} -> {new}  ({source})")
    if not lines:
        lines.append("no crate added or changed in Cargo.lock")
    return lines


def cell(text):
    """A lock value as an inert table cell: a code span, so markdown in it never renders."""
    return "`" + text.replace("`", "'").replace("|", "\\|") + "`"


def summary(added, changed):
    rows = ["### Cargo.lock: crates added or changed", "",
            "| change | crate | version | source |", "|---|---|---|---|"]
    rows += [f"| new | {cell(n)} | {cell(v)} | {cell(s)} |" for n, v, s in added]
    rows += [f"| version | {cell(n)} | {cell(o)} → {cell(v)} | {cell(s)} |" for n, o, v, s in changed]
    if not added and not changed:
        rows.append("| none | | | |")
    return "\n".join(rows) + "\n"


def selftest():
    base = '''version = 3

[[package]]
name = "a"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "b"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "local"
version = "0.1.0"
'''
    head = base.replace('name = "b"\nversion = "0.1.0"', 'name = "b"\nversion = "0.2.0"') + '''
[[package]]
name = "c"
version = "2.0.0"
source = "git+https://example.invalid/c?rev=abc#abc"
dependencies = [
 "a",
]
'''
    added, changed = diff(packages(base), packages(head))
    cases = [
        (added == [("c", "2.0.0", "git+https://example.invalid/c?rev=abc#abc")], "a new crate is listed with its source"),
        (changed == [("b", "0.1.0", "0.2.0", "registry+https://github.com/rust-lang/crates.io-index")], "a version change is listed"),
        (all(n != "a" and n != "local" for n, *_ in added + changed), "unchanged crates are not listed"),
        (diff(packages(base), packages(base)) == ([], []), "an identical lock lists nothing"),
        (packages("")  == {}, "a missing base lock parses as empty"),
        ("NEW      c 2.0.0" in render(added, changed)[0], "render names the new crate first"),
        ("| new | `c` |" in summary(added, changed), "the step summary carries the new crate"),
        (summary([("x|y", "1`2", "[a](https://e.invalid) ![i](https://e.invalid/i.png)")], []).splitlines()[-1]
         == "| new | `x\\|y` | `1'2` | `[a](https://e.invalid) ![i](https://e.invalid/i.png)` |",
         "a pipe, a backtick or markdown in a lock value stays inside its code-span cell"),
    ]
    bad = [why for ok, why in cases if not ok]
    for why in bad:
        print("FAIL", why)
    print(f"lock-new-crates selftest: {len(cases) - len(bad)}/{len(cases)} ok")
    return 1 if bad else 0


def main(argv):
    if argv[1:] == ["--selftest"]:
        return selftest()
    if len(argv) not in (2, 3):
        print(__doc__)
        return 2
    base = packages(lock_at(argv[1]))
    head = packages(lock_at(argv[2] if len(argv) == 3 else None))
    added, changed = diff(base, head)
    print("\n".join(render(added, changed)))
    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a") as f:
            f.write(summary(added, changed))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
