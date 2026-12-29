#!/usr/bin/env python3
"""REL-changelog-line: a PR that changes crates/ or web/ adds a CHANGELOG line, or says why not.

docs/plans/releases-and-flags.md §1.3: every PR adds one line under `## [Unreleased]` in CHANGELOG.md,
or carries the `no-changelog` label. A release PR, which turns `[Unreleased]` into `[X.Y.Z] - date`, passes
by adding the heading of the version it bumps the workspace to; a version heading without that bump
does not count.

  changelog_lint.py --base <ref> [--event $GITHUB_EVENT_PATH]

A Security line under [Unreleased] stays generic until its release (no finding number, path, exploit or
affected configuration; the CHANGELOG header says why). A script cannot judge "generic", so a Security
line that looks specific is a WARNING, never a failure.

The diff is `<base>...HEAD` (what the PR adds over the merge base). Labels come from the pull_request
event payload; locally, pass none and the label escape does not apply.
"""
import argparse
import json
import os
import re
import subprocess
import sys
import tomllib

LABEL = "no-changelog"
WATCHED = ("crates/", "web/")
UNRELEASED = re.compile(r"^## \[Unreleased\]\s*$")
SECTION = re.compile(r"^## \[")
ENTRY = re.compile(r"^\s*- \S")
SUBSECTION = re.compile(r"^### +(\S.*?)\s*$")
SPECIFIC = [
    (re.compile(r"\bfinding\s*#?\d+|\bF\d{3}\b|\b0\d{2}\b", re.I), "a finding number"),
    (re.compile(r"\bCVE-\d{4}-\d+|\bGHSA-", re.I), "an advisory id"),
    (re.compile(r"[\w.-]+/[\w.-]+/|\b[\w-]+\.(?:rs|ts|tsx|js|py|sh|ya?ml|toml|db|sock)\b"), "a path"),
    (re.compile(r"\b(?:exploit|PoC|proof of concept|bypass(?:es|ed)? via|payload)\b", re.I), "exploit detail"),
    (re.compile(r"\b[A-Z][A-Z0-9]*_[A-Z0-9_]+\b|\bwhen\s+\S+\s*=", 0), "a configuration"),
]
HUNK = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")


def unreleased_span(lines):
    """1-based [start, end) of the lines under `## [Unreleased]`, or None."""
    start = next((i + 1 for i, line in enumerate(lines) if UNRELEASED.match(line)), None)
    if start is None:
        return None
    end = next((i + 1 for i in range(start, len(lines)) if SECTION.match(lines[i])), len(lines) + 1)
    return start + 1, end


def added_line_numbers(unified_zero_diff):
    numbers = []
    for line in unified_zero_diff.splitlines():
        m = HUNK.match(line)
        if m:
            first, count = int(m.group(1)), int(m.group(2) if m.group(2) is not None else 1)
            numbers += range(first, first + count)
    return numbers


def security_warnings(changelog_text, added):
    """Added Security lines under [Unreleased] that look specific: (line number, text, why)."""
    if changelog_text is None:
        return []
    lines = changelog_text.splitlines()
    span = unreleased_span(lines)
    if span is None:
        return []
    heading_at = {}
    current = None
    for n in range(span[0], span[1]):
        m = SUBSECTION.match(lines[n - 1])
        if m:
            current = m.group(1).lower()
        heading_at[n] = current
    warnings = []
    for n in added:
        if heading_at.get(n) != "security" or not ENTRY.match(lines[n - 1]):
            continue
        hits = [why for pattern, why in SPECIFIC if pattern.search(lines[n - 1])]
        if hits:
            warnings.append((n, lines[n - 1].strip(), ", ".join(hits)))
    return warnings


def verdict(changed, labels, changelog_text, added, bumped_to=None):
    """(ok, reason)."""
    touched = sorted(p for p in changed if p.startswith(WATCHED))
    if not touched:
        return True, "no change under crates/ or web/"
    if LABEL in labels:
        return True, f"labelled {LABEL}"
    if changelog_text is None:
        return False, "CHANGELOG.md is missing"
    lines = changelog_text.splitlines()
    added_text = [lines[n - 1] for n in added if 0 < n <= len(lines)]
    if bumped_to and any(line.startswith(f"## [{bumped_to}]") for line in added_text):
        return True, f"a release: bumps to {bumped_to} and adds its heading"
    span = unreleased_span(lines)
    if span is None:
        return False, "CHANGELOG.md has no `## [Unreleased]` section"
    entries = [n for n in added if span[0] <= n < span[1] and ENTRY.match(lines[n - 1])]
    if entries:
        return True, f"adds {len(entries)} line(s) under [Unreleased]"
    sample = ", ".join(touched[:3]) + (" …" if len(touched) > 3 else "")
    return False, (f"changes {sample} but adds no `- …` line under `## [Unreleased]` in CHANGELOG.md; "
                   f"add one, or label the PR `{LABEL}`")


def git(*args):
    r = subprocess.run(["git", *args], capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit(f"REL-changelog-line: git {' '.join(args)} failed: {r.stderr.strip()}")
    return r.stdout


def workspace_version_at(rev):
    shown = subprocess.run(["git", "show", f"{rev}:Cargo.toml"], capture_output=True, text=True)
    if shown.returncode != 0:
        return None
    try:
        return tomllib.loads(shown.stdout).get("workspace", {}).get("package", {}).get("version")
    except tomllib.TOMLDecodeError:
        return None


def labels_from(event_path):
    if not event_path:
        return set()
    with open(event_path) as f:
        event = json.load(f)
    return {label.get("name") for label in (event.get("pull_request") or {}).get("labels", [])}


def selftest():
    log = "# Changelog\n\n## [Unreleased]\n\n### Added\n- old entry\n- new entry\n\n## [0.1.0]\n\n- older\n"
    log_lines = log.splitlines()
    new_entry = log_lines.index("- new entry") + 1
    older = log_lines.index("- older") + 1
    heading = log_lines.index("### Added") + 1
    released = log.replace("## [Unreleased]\n\n### Added\n- old entry\n- new entry\n",
                           "## [Unreleased]\n\n## [0.2.0] - 2027-01-02\n\n### Added\n- old entry\n- new entry\n")
    release_heading = released.splitlines().index("## [0.2.0] - 2027-01-02") + 1
    crates = ["crates/wheeld/src/main.rs"]
    cases = [
        ("docs-only PR", verdict(["docs/x.md"], set(), log, []), True),
        ("crate change, entry added", verdict(crates, set(), log, [new_entry]), True),
        ("web change, entry added", verdict(["web/src/a.ts"], set(), log, [new_entry]), True),
        ("crate change, no CHANGELOG edit", verdict(crates, set(), log, []), False),
        ("crate change, labelled", verdict(crates, {LABEL}, log, []), True),
        ("another label does not count", verdict(crates, {"changelog"}, log, []), False),
        ("entry added to an old release", verdict(crates, set(), log, [older]), False),
        ("only a subsection heading added", verdict(crates, set(), log, [heading]), False),
        ("release PR adds the version heading", verdict(crates, set(), released, [release_heading], "0.2.0"), True),
        ("a version heading with no bump", verdict(crates, set(), released, [release_heading]), False),
        ("a heading for another version than the bump",
         verdict(crates, set(), released, [release_heading], "0.3.0"), False),
        ("no Unreleased section", verdict(crates, set(), "# Changelog\n- x\n", [2]), False),
        ("no CHANGELOG at all", verdict(crates, set(), None, []), False),
        ("a path merely containing crates/", verdict(["docs/crates/x.md"], set(), log, []), True),
    ]
    sec = ("## [Unreleased]\n\n### Security\n- Hardened host file permissions.\n"
           "- Fixed finding 066: /data/host.db was 0644 when WHEEL_RUN_DIR is set.\n"
           "### Fixed\n- Closed crates/wheel-engine/src/host/store.rs race.\n\n## [0.1.0]\n\n### Security\n- F066 old\n")
    sec_lines = sec.splitlines()
    generic, specific, fixed, old = (sec_lines.index(l) + 1 for l in (
        "- Hardened host file permissions.",
        "- Fixed finding 066: /data/host.db was 0644 when WHEEL_RUN_DIR is set.",
        "- Closed crates/wheel-engine/src/host/store.rs race.",
        "- F066 old"))
    warning_cases = [
        ("a generic Security line", security_warnings(sec, [generic]), 0),
        ("a specific Security line", security_warnings(sec, [specific]), 1),
        ("a path under Fixed is not a Security line", security_warnings(sec, [fixed]), 0),
        ("a released Security line is not checked", security_warnings(sec, [old]), 0),
    ]
    for name, got, want in warning_cases:
        cases.append((name, (len(got) == want, f"{got}"), True))
    specific_hits = security_warnings(sec, [specific])
    if not specific_hits or not all(k in specific_hits[0][2] for k in ("finding", "path", "configuration")):
        print(f"SELFTEST FAIL the specific line names what it found: {specific_hits}")
        cases.append(("why", (False, ""), True))
    hunks = added_line_numbers("@@ -5,0 +6,2 @@\n+a\n+b\n@@ -9 +11 @@\n-x\n+y\n@@ -20,3 +23,0 @@\n")
    failed = 0
    for name, (ok, reason), want in cases:
        if ok != want:
            print(f"SELFTEST FAIL {name}: ok={ok} ({reason}), want {want}")
            failed += 1
    if hunks != [6, 7, 11]:
        print(f"SELFTEST FAIL hunk parsing: {hunks}")
        failed += 1
    escaped = workflow_command_data("100% done\r\n::error::x")
    if escaped != "100%25 done%0D%0A::error::x":
        print(f"SELFTEST FAIL workflow-command escaping: {escaped}")
        failed += 1
    if not failed:
        print(f"REL-changelog-line selftest: {len(cases) + 2} cases ok")
    return 1 if failed else 0


def workflow_command_data(text: str) -> str:
    """Escapes a GitHub workflow-command payload so a % or line break in PR text can't garble the annotation."""
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--selftest", action="store_true")
    parser.add_argument("--base", help="the PR's base ref, e.g. origin/main")
    parser.add_argument("--event", help="pull_request event JSON (for labels)")
    args = parser.parse_args()
    if args.selftest:
        return selftest()
    if not args.base:
        parser.error("--base is required")
    changed = git("diff", "--name-only", f"{args.base}...HEAD").split()
    try:
        changelog = git("show", "HEAD:CHANGELOG.md")
    except SystemExit:
        changelog = None
    added = added_line_numbers(git("diff", "-U0", f"{args.base}...HEAD", "--", "CHANGELOG.md"))
    merge_base = git("merge-base", args.base, "HEAD").strip()
    head_version = workspace_version_at("HEAD")
    bumped_to = head_version if head_version and head_version != workspace_version_at(merge_base) else None
    ok, reason = verdict(changed, labels_from(args.event), changelog, added, bumped_to)
    annotate = os.environ.get("GITHUB_ACTIONS") == "true"
    for n, text, why in security_warnings(changelog, added):
        message = (f"CHANGELOG.md:{n}: this Security line may be too specific before release ({why}); "
                   f"keep it generic until the release PR: {text}")
        print(f"::warning file=CHANGELOG.md,line={n}::{workflow_command_data(message)}" if annotate else f"WARN REL-changelog-line: {message}")
    print(f"{'REL-changelog-line' if ok else 'FAIL REL-changelog-line'}: {reason}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
