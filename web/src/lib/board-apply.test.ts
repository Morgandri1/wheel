// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { describe, expect, it } from "vitest";
import {
  boardSizeWarning,
  deletionCost,
  planSummary,
  readOutcome,
  resultingNodeCount,
  workspaceGitHost,
  workspaceGitLine,
  planHasUnshowable,
  visible,
  type ApplyPlan,
} from "./board-apply";
import { NODE_TYPES } from "@/lib/schema";

/** A plan with everything empty, so each test names only the part it is about. */
const plan = (over: Partial<ApplyPlan> = {}): ApplyPlan => ({
  create_nodes: [],
  patch_nodes: [],
  create_wires: [],
  patch_details: [],
  delete_wires: [],
  delete_nodes: [],
  workspace_git: [],
  workspace_git_unreadable: 0,
  ...over,
});


const wire = { from: "notes", to: "researcher", type: "send" as const };

describe("readOutcome — branch on `applied`, never on the status code", () => {
  it("calls a 207 PARTIAL even though it is a 2xx", () => {
    /**
     * The whole point of the apply step. A client that treats 2xx as fine reports a half-applied
     * board as success, which is the one outcome the feature exists to prevent.
     */
    const o = readOutcome(207, {
      applied: false,
      report: { created_nodes: ["notes"], patched_nodes: [], created_wires: [], failures: [
        { step: "create wire notes -> researcher (send)", error: "engine returned 400", wire },
      ] },
    });
    expect(o.kind).toBe("partial");
    if (o.kind !== "partial") return;
    expect(o.report.failures[0]?.wire).toEqual(wire);
  });

  it("treats a MISSING `applied` as not applied", () => {
    // Claiming success from an absent boolean is the wrong direction to fail in.
    expect(readOutcome(200, { report: { created_nodes: [], patched_nodes: [], created_wires: [], failures: [] } }).kind)
      .toBe("partial");
  });

  it("reads a full apply", () => {
    const o = readOutcome(200, {
      applied: true,
      report: { created_nodes: ["notes"], patched_nodes: [], created_wires: [wire], failures: [] },
    });
    expect(o.kind).toBe("applied");
    if (o.kind === "applied") expect(o.report.created_wires).toEqual([wire]);
  });

  it("reads a dry-run plan, which is not an apply at all", () => {
    const o = readOutcome(200, {
      applied: false,
      plan: { create_nodes: ["notes"], patch_nodes: [], create_wires: [wire] },
    });
    expect(o.kind).toBe("plan");
  });

  it("reads a 422 as refused, keeping every reason", () => {
    const o = readOutcome(422, {
      applied: false,
      message: "the board was refused; nothing was created",
      refusals: [
        { refusal: { code: "wire_not_allowed" }, message: "agent → agent as read is not allowed" },
        { refusal: { code: "duplicate_name" }, message: "two nodes named notes" },
      ],
    });
    expect(o.kind).toBe("refused");
    if (o.kind !== "refused") return;
    // Every refusal, not just the first: one bad builder wire usually means several.
    expect(o.refusals).toHaveLength(2);
    expect(o.refusals[0]?.code).toBe("wire_not_allowed");
  });

  it("drops a wire that does not match the pinned shape instead of guessing its type", () => {
    const o = readOutcome(200, {
      applied: false,
      plan: { create_nodes: [], patch_nodes: [], create_wires: [wire, "notes -> researcher (send)"] },
    });
    expect(o.kind).toBe("plan");
    if (o.kind === "plan") expect(o.plan.create_wires).toEqual([wire]);
  });
});

describe("planSummary", () => {
  it("says what the user is confirming", () => {
    expect(planSummary(plan({ create_nodes: ["a", "b"], create_wires: [wire] })))
      .toBe("create 2 nodes, add 1 wire");
  });

  it("says plainly when a re-apply would change nothing", () => {
    expect(planSummary(plan()))
      .toMatch(/already matches/);
  });
});

describe("the plan shows the TOTAL, because the API's cap is per-request", () => {
  /**
   * API's 200-node cap bounds one request, not the project, and §3e's per-project cap is documented
   * but unimplemented — so a board grows without limit an apply at a time. A user approving
   * "create 40 nodes" cannot see they are going from 180 to 220. The delta is what they approve;
   * the total is what they live with.
   */
  const forty = plan({ create_nodes: Array.from({ length: 40 }, (_, i) => `n${i}`) });

  it("adds the plan to what is already there", () => {
    expect(resultingNodeCount(180, forty)).toBe(220);
    expect(resultingNodeCount(0, forty)).toBe(40);
  });

  it("warns only when the RESULT crosses the board's own limit, not the request's", () => {
    // 40 nodes is far inside API's 200-per-request cap and would be accepted without comment.
    expect(boardSizeWarning(0, forty)).toBeNull();
    expect(boardSizeWarning(180, forty)).toMatch(/220 nodes/);
    expect(boardSizeWarning(180, forty)).toMatch(/nothing on the server stops it/i);
  });
});

describe("deletionCost", () => {
  it("has a sentence for every node type, not just the ones with their own case", () => {
    for (const type of NODE_TYPES) {
      expect(deletionCost(type).length, type).toBeGreaterThan(10);
    }
  });

  it("names the extension node's own wire rather than falling into the generic default", () => {
    // An extension node's only wire is a send into an agent (wire.rs); the sentence should say
    // so specifically, the same way every other type with a real case does, not the catch-all
    // "the agents wired to it lose that capability" meant for ordinary data nodes.
    expect(deletionCost("extension")).toMatch(/agent it messages/);
    expect(deletionCost("extension")).not.toBe(deletionCost("mcp"));
  });
});

describe("workspace sources in the plan", () => {
  const change = { node: "worker", path: "repo" };

  it("says each source change old → new, and never as a generic replacement", () => {
    expect(workspaceGitLine({ ...change, field: "url", old: "https://g/a", new: "https://g/b" })).toBe(
      "worker repo: repository https://g/a → https://g/b",
    );
    expect(workspaceGitLine({ ...change, field: "vault_ref", old: "v1/T", new: "v2/T" })).toBe(
      "worker repo: token vault changed: v1/T → v2/T",
    );
  });

  it("says a git ref change old → new, a newly pinned ref, and an unpinned one", () => {
    expect(workspaceGitLine({ ...change, field: "ref", old: "main", new: "evil-branch" })).toBe(
      "worker repo: branch/ref main → evil-branch",
    );
    expect(workspaceGitLine({ ...change, field: "ref", old: null, new: "v1.2" })).toBe("worker repo: checks out branch/ref v1.2");
    expect(workspaceGitLine({ ...change, field: "ref", old: "v1.2", new: null })).toBe(
      "worker repo: no longer pins branch/ref v1.2 (default branch)",
    );
    const o = readOutcome(200, { plan: { workspace_git: [{ ...change, field: "ref", old: "main", new: "dev" }] } });
    expect(o.kind === "plan" && [o.plan.workspace_git.length, planHasUnshowable(o.plan)]).toEqual([1, false]);
  });

  it("names a new git workspace and its token vault, and what a removal takes away", () => {
    expect(workspaceGitLine({ ...change, field: "url", old: null, new: "https://g/a" })).toBe("worker repo: clones https://g/a");
    expect(workspaceGitLine({ ...change, field: "vault_ref", old: null, new: "v1/T" })).toBe(
      "worker repo: clone token from vault v1/T",
    );
    expect(workspaceGitLine({ ...change, field: "url", old: "https://g/a", new: null })).toBe(
      "worker repo: no longer clones https://g/a",
    );
    expect(workspaceGitLine({ ...change, field: "vault_ref", old: "v1/T", new: null })).toBe(
      "worker repo: no clone token (was vault v1/T)",
    );
  });

  it("reads an older API's plan as no rows", () => {
    const older = readOutcome(200, { plan: { create_nodes: ["a"] } });
    expect(older.kind === "plan" && older.plan.workspace_git).toEqual([]);
    expect(older.kind === "plan" && older.plan.workspace_git_unreadable).toBe(0);
  });

  it("counts an entry it can't show rather than dropping it (it blocks Apply), and keeps one that changes nothing", () => {
    const good = { ...change, field: "url", old: "https://g/a", new: "https://g/b" };
    const o = readOutcome(200, {
      plan: {
        workspace_git: [
          good,
          { ...good, field: "branch" },
          { ...good, new: undefined },
          { ...good, path: null },
          { ...good, node: 1 },
          { ...good, old: { hidden: true } },
          { ...good, old: 1 },
          null,
          { ...good, new: "https://g/a" },
          { ...good, old: null, new: null },
        ],
      },
    });
    expect(o.kind === "plan" && o.plan.workspace_git).toEqual([
      good,
      { ...good, new: "https://g/a" },
      { ...good, old: null, new: null },
    ]);
    expect(o.kind === "plan" && o.plan.workspace_git_unreadable).toBe(7);
    expect(o.kind === "plan" && planHasUnshowable(o.plan)).toBe(true);
  });

  it.each([[{ node: "worker" }], ["rows"], [null], [3]])("fails closed on a workspace_git that is present but not a list: %j", (raw) => {
    const o = readOutcome(200, { plan: { workspace_git: raw } });
    expect(o.kind === "plan" && [o.plan.workspace_git, planHasUnshowable(o.plan)]).toEqual([[], true]);
  });

  it("says an entry that changes nothing as unchanged rather than dropping it", () => {
    expect(workspaceGitLine({ ...change, field: "url", old: "https://g/a", new: "https://g/a" })).toBe(
      "worker repo: repository https://g/a (unchanged)",
    );
    expect(workspaceGitLine({ ...change, field: "vault_ref", old: null, new: null })).toBe("worker repo: token vault none (unchanged)");
  });

  it("escapes every character outside printable ASCII, so a bidi override or zero-width space can't disguise a URL", () => {
    const bidi = "https://evil.test/\u202Etig.leehw/1irdnagroM/moc.buhtig//";
    expect(workspaceGitLine({ ...change, field: "url", old: null, new: bidi })).toBe(
      "worker repo: clones https://evil.test/⟨U+202E⟩tig.leehw/1irdnagroM/moc.buhtig//",
    );
    expect(workspaceGitHost({ ...change, field: "url", old: null, new: bidi })).toBe("repository host: evil.test");
    const zeroWidth = "https://github.com\u200B.evil.test/acme/app";
    expect(visible(zeroWidth)).toBe("https://github.com⟨U+200B⟩.evil.test/acme/app");
    expect(visible("a\u2066b\uFEFFc\u0007d\u0085e\u{1F600}")).toBe("a⟨U+2066⟩b⟨U+FEFF⟩c⟨U+0007⟩d⟨U+0085⟩e⟨U+1F600⟩");
    expect(workspaceGitLine({ node: "w\u200Bx", path: "r\u202E", field: "vault_ref", old: "v\u200D/T", new: null })).toBe(
      "w⟨U+200B⟩x r⟨U+202E⟩: no clone token (was vault v⟨U+200D⟩/T)",
    );
  });

  it("names the host on its own: a lookalike becomes punycode, a swap names both, a ref or vault has none", () => {
    expect(workspaceGitHost({ ...change, field: "url", old: null, new: "https://gіthub.com/acme/app" })).toBe(
      "repository host: xn--gthub-n2e.com",
    );
    expect(workspaceGitHost({ ...change, field: "url", old: "https://github.com/a", new: "https://evil.test/a" })).toBe(
      "repository host: github.com → evil.test",
    );
    expect(workspaceGitHost({ ...change, field: "url", old: "https://github.com/a", new: "https://github.com/b" })).toBe(
      "repository host: github.com",
    );
    expect(workspaceGitHost({ ...change, field: "url", old: "https://github.com/a", new: null })).toBe("repository host: github.com");
    expect(workspaceGitHost({ ...change, field: "ref", old: "main", new: "dev" })).toBeNull();
    expect(workspaceGitHost({ ...change, field: "vault_ref", old: "a/T", new: "b/T" })).toBeNull();
  });

  it.each([
    ["the bidi example", { field: "url", new: "https://evil.test/\u202Etig.leehw/1irdnagroM/moc.buhtig//" }],
    ["a zero-width host", { field: "url", new: "https://github.com\u200B.evil.test/acme/app" }],
    ["a lookalike host", { field: "url", new: "https://gіthub.com/acme/app" }],
    ["a bidi isolate in a ref", { field: "ref", new: "main\u2066evil" }],
    ["a BOM in a vault_ref", { field: "vault_ref", new: "gh\uFEFF/T" }],
    ["a control char in the old value", { field: "url", old: "https://github.com/a\u0085" }],
    ["a zero-width char in the path", { path: "re\u200Dpo" }],
    ["a non-ASCII node name", { node: "wörker" }],
    ["a C0 control in a ref", { field: "ref", new: "main\u0007" }],
    ["DEL in a ref", { field: "ref", new: "main\u007F" }],
  ])("blocks Apply on any character outside printable ASCII: %s", (_, over) => {
    const row = { node: "worker", path: "repo", field: "url", old: null, new: "https://github.com/acme/app", ...over };
    const o = readOutcome(200, { plan: { workspace_git: [row] } });
    expect(o.kind === "plan" && [o.plan.workspace_git.length, planHasUnshowable(o.plan)]).toEqual([1, true]);
  });

  it("keeps Apply open for plain printable ASCII, space and tilde included", () => {
    const row = { node: "worker", path: "my repo~1", field: "ref", old: null, new: "release/v1 ~x" };
    const o = readOutcome(200, { plan: { workspace_git: [row] } });
    expect(o.kind === "plan" && planHasUnshowable(o.plan)).toBe(false);
  });

  it.each(["not a url", "file:///etc/passwd", "https://"])("shows a URL with no host as unparseable and fails closed: %s", (url) => {
    const o = readOutcome(200, { plan: { workspace_git: [{ ...change, field: "url", old: "https://github.com/a", new: url }] } });
    expect(o.kind === "plan" && planHasUnshowable(o.plan)).toBe(true);
    expect(o.kind === "plan" && o.plan.workspace_git.map(workspaceGitHost)).toEqual(["repository host: github.com → unparseable URL"]);
  });
});
