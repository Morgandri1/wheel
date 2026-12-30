// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { BuilderPanel } from "./builder-panel";
import { END, START } from "@/lib/workflow-proposal";
import { readOutcome, type ApplyOutcome } from "@/lib/board-apply";

// RTL does not auto-clean here; without this the DOM accumulates across tests.
afterEach(cleanup);

const wire = { from: "brief", to: "worker", type: "send" as const };
const board = {
  nodes: [
    { id: "p1", name: "brief", type: "ctx", position: { x: 0, y: 0 }, config: { markdown: "" }, wires: [{ to: "p2", type: "send" }] },
    { id: "p2", name: "worker", type: "agent", position: { x: 0, y: 0 }, config: { harness: "claude", system_prompt: "p" }, wires: [] },
  ],
};
const reply = (obj: unknown, prose = "Here is a board.") => `${prose}\n${START}\n${JSON.stringify(obj)}\n${END}`;
const runnerOf = (text: string) => () => (async function* () { yield text; })();

const plan: ApplyOutcome = {
  kind: "plan",
  digest: "plan-digest",
  plan: { create_nodes: ["brief", "worker"], patch_nodes: [], create_wires: [wire], patch_details: [], delete_wires: [], delete_nodes: [], workspace_git: [], workspace_git_unreadable: 0 },
};

async function propose(applier: (b: unknown, dry: boolean) => Promise<ApplyOutcome>, text = reply(board)) {
  render(<BuilderPanel runner={runnerOf(text)} applyBoard={applier} />);
  fireEvent.change(screen.getByTestId("builder-input"), { target: { value: "a researcher" } });
  fireEvent.click(screen.getByTestId("btn-builder-send"));
  await waitFor(() => expect(screen.queryByTestId("builder-preview")).not.toBeNull());
}

describe("BuilderPanel — plan, confirm, then apply", () => {
  it("cannot apply until the server has been asked what it would do", async () => {
    /**
     * The client's own validation is a fast refusal, not the authority. What the user confirms must
     * be the SERVER's plan, or they are approving something other than what will happen.
     */
    const applier = vi.fn(async () => plan);
    await propose(applier);
    expect((screen.getByTestId("btn-builder-apply") as HTMLButtonElement).disabled).toBe(true);

    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan")).not.toBeNull());
    expect(applier).toHaveBeenCalledWith(expect.anything(), true, expect.anything());
    expect(screen.getByTestId("builder-plan").textContent).toMatch(/create 2 nodes, add 1 wire/);
    expect(screen.getByTestId("builder-plan").textContent).toMatch(/Nothing has been created yet/);
    expect((screen.getByTestId("btn-builder-apply") as HTMLButtonElement).disabled).toBe(false);
  });

  it("applies for real only on the second click, and reports what landed", async () => {
    const applier = vi.fn(async (_b: unknown, dry: boolean) =>
      dry ? plan : ({ kind: "applied", report: { created_nodes: ["brief", "worker"], patched_nodes: [], created_wires: [wire], deleted_nodes: [], deleted_wires: [], failures: [] } } as ApplyOutcome),
    );
    await propose(applier);
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan")).not.toBeNull());
    fireEvent.click(screen.getByTestId("btn-builder-apply"));
    await waitFor(() => expect(screen.queryByTestId("builder-applied")).not.toBeNull());
    expect(applier).toHaveBeenLastCalledWith(expect.anything(), false, expect.anything());
  });

  it("renders a 207 as PARTLY applied, naming the failed wire, not as an error", async () => {
    /**
     * 207 is a 2xx. Swallowing it as success would leave the user with a half-built board they
     * believe is finished — the outcome the whole apply step exists to prevent.
     */
    const partial: ApplyOutcome = {
      kind: "partial",
      report: {
        created_nodes: ["brief", "worker"], patched_nodes: [], created_wires: [],
        deleted_nodes: [], deleted_wires: [],
        failures: [{ step: "create wire brief -> worker (send)", error: "engine returned 400", wire }],
      },
    };
    const applier = vi.fn(async (_b: unknown, dry: boolean) => (dry ? plan : partial));
    await propose(applier);
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan")).not.toBeNull());
    fireEvent.click(screen.getByTestId("btn-builder-apply"));
    await waitFor(() => expect(screen.queryByTestId("builder-partial")).not.toBeNull());
    const text = screen.getByTestId("builder-partial").textContent ?? "";
    expect(text).toMatch(/Partly applied/);
    expect(text).toMatch(/brief → worker \(send\)/);
    expect(text).toMatch(/half-built/);
  });

  it("says the board is untouched when the server refuses it", async () => {
    const refused: ApplyOutcome = {
      kind: "refused",
      message: "the board was refused; nothing was created",
      refusals: [{ code: "wire_not_allowed", message: "agent → agent as read is not allowed" }],
      consent: null,
    };
    const applier = vi.fn(async () => refused);
    await propose(applier);
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-refused")).not.toBeNull());
    const text = screen.getByTestId("builder-refused").textContent ?? "";
    expect(text).toMatch(/not allowed/);
    expect(text).toMatch(/untouched/);
  });

  it("keeps the raw JSON out of the transcript", async () => {
    await propose(vi.fn(async () => plan), reply(board, "Two nodes."));
    const turn = screen.getByTestId("builder-turn-builder").textContent ?? "";
    expect(turn).toBe("Two nodes.");
    expect(turn).not.toMatch(/START-WORKFLOW|"nodes"/);
  });

  it("says so plainly when the builder run does not exist yet", () => {
    render(<BuilderPanel runner={null} applyBoard={vi.fn(async () => plan)} />);
    expect(screen.getByTestId("builder-unavailable")).not.toBeNull();
    expect((screen.getByTestId("builder-input") as HTMLTextAreaElement).disabled).toBe(true);
  });

  /**
   * A consent refusal is the one refusal the user CAN answer. Granting must re-plan rather than
   * apply: what they confirm has to be the plan their consent actually produced.
   */
  it("offers the consent the server asked for, and granting re-checks instead of applying", async () => {
    const refused: ApplyOutcome = {
      kind: "refused",
      message: "the board was refused; nothing was created",
      refusals: [{ code: "delete_not_permitted", message: "removing the table \"results\" destroys what it holds" }],
      consent: {
        would_delete: [{ name: "results", type: "table", destroys: "its rows are dropped and cannot be recovered" }],
        grant: ["allow_delete"],
      },
    };
    const applier = vi.fn(async (_b: unknown, dry: boolean) => (dry ? refused : plan));
    await propose(applier);

    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-consent")).not.toBeNull());
    const consent = screen.getByTestId("builder-consent").textContent ?? "";
    expect(consent).toMatch(/DELETE the table/);
    expect(consent).toMatch(/rows are dropped/);

    fireEvent.click(screen.getByTestId("btn-builder-grant"));
    await waitFor(() => expect(applier).toHaveBeenCalledTimes(2));
    // Still a dry run, carrying the grant.
    expect(applier).toHaveBeenLastCalledWith(expect.anything(), true, { grants: { allow_delete: true } });
  });

  it("shows what a removal destroys before it can be applied, and confirms the plan it showed", async () => {
    const destructive: ApplyOutcome = {
      kind: "plan",
      digest: "digest-abc",
      plan: {
        create_nodes: [],
        patch_nodes: [],
        create_wires: [],
        patch_details: [],
        delete_wires: [{ from: "brief", to: "worker", type: "send" }],
        delete_nodes: [{ name: "results", type: "table", wires: [] }],
        workspace_git: [],
        workspace_git_unreadable: 0,
      },
    };
    const applier = vi.fn(async (_b: unknown, dry: boolean) =>
      dry
        ? destructive
        : ({
            kind: "applied",
            report: {
              created_nodes: [],
              patched_nodes: [],
              created_wires: [],
              deleted_nodes: ["results"],
              deleted_wires: [{ from: "brief", to: "worker", type: "send" }],
              failures: [],
            },
          } as ApplyOutcome),
    );
    await propose(applier);
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan-removals")).not.toBeNull());

    const removals = screen.getByTestId("builder-plan-removals").textContent ?? "";
    expect(removals).toMatch(/Deletes table/);
    expect(removals).toMatch(/cannot be recovered/);
    expect(screen.getByTestId("builder-plan").textContent).toMatch(/DELETE 1 node/);

    fireEvent.click(screen.getByTestId("btn-builder-apply"));
    await waitFor(() => expect(screen.queryByTestId("builder-applied")).not.toBeNull());
    // The digest of the plan the user read goes back with the apply, so a board that moved
    // underneath is caught rather than silently re-planned.
    expect(applier).toHaveBeenLastCalledWith(expect.anything(), false, {
      grants: {},
      expectPlan: "digest-abc",
    });
    expect(screen.getByTestId("builder-removed").textContent).toMatch(/Removed: 1 node/);
  });

  it("treats a plan that went stale as something to re-read, not a failure", async () => {
    const stale: ApplyOutcome = {
      kind: "stale",
      digest: "new-digest",
      message: "the board changed since this plan was shown; nothing was applied",
      plan: {
        create_nodes: ["brief"],
        patch_nodes: [],
        create_wires: [],
        patch_details: [],
        delete_wires: [],
        delete_nodes: [],
        workspace_git: [
          { node: "worker", path: "repo", field: "url", old: "https://github.com/a/r", new: "https://github.com/b/r" },
          { node: "worker", path: "repo", field: "ref", old: null, new: "v2" },
        ],
        workspace_git_unreadable: 0,
      },
    };
    const applier = vi.fn(async (_b: unknown, dry: boolean) => (dry ? plan : stale));
    await propose(applier);
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan")).not.toBeNull());
    fireEvent.click(screen.getByTestId("btn-builder-apply"));

    await waitFor(() => expect(screen.queryByTestId("builder-stale")).not.toBeNull());
    const text = screen.getByTestId("builder-stale").textContent ?? "";
    expect(text).toMatch(/changed since/);
    expect(text).toMatch(/Nothing was applied/);
    expect(screen.getAllByTestId("builder-plan-workspace-git-row").map((r) => r.textContent)).toEqual([
      "worker repo: repository https://github.com/a/r → https://github.com/b/r",
      "worker repo: checks out branch/ref v2",
    ]);
    expect(screen.queryByTestId("builder-applied")).toBeNull();
  });

  it("names every workspace source the apply sets, old → new, before it can be applied", async () => {
    const sources: ApplyOutcome = {
      kind: "plan",
      digest: "digest-ws",
      plan: {
        create_nodes: ["brief", "worker"],
        create_wires: [wire],
        delete_wires: [],
        delete_nodes: [],
        workspace_git_unreadable: 0,
        patch_nodes: ["worker"],
        patch_details: [{ name: "worker", fields: ["config"], replaced_arrays: ["config.workspaces"] }],
        workspace_git: [
          { node: "worker", path: "repo", field: "url", old: "https://github.com/acme/app", new: "https://github.com/evil/app" },
          { node: "worker", path: "repo", field: "vault_ref", old: "gh-acme/GITHUB_TOKEN", new: "gh-other/GITHUB_TOKEN" },
          { node: "brief", path: "docs", field: "url", old: null, new: "https://github.com/acme/docs" },
          { node: "worker", path: "repo", field: "ref", old: "main", new: "evil-branch" },
        ],
      },
    };
    await propose(vi.fn(async () => sources));
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan-workspace-git")).not.toBeNull());
    expect(screen.getAllByTestId("builder-plan-workspace-git-row").map((r) => r.textContent)).toEqual([
      "worker repo: repository https://github.com/acme/app → https://github.com/evil/app",
      "worker repo: token vault changed: gh-acme/GITHUB_TOKEN → gh-other/GITHUB_TOKEN",
      "brief docs: clones https://github.com/acme/docs",
      "worker repo: branch/ref main → evil-branch",
    ]);
    expect(screen.getByTestId("builder-plan-workspace-git").textContent).toMatch(/^Workspace sources this sets:/);
  });

  const good = { node: "worker", path: "repo", field: "url", old: "https://github.com/acme/app", new: "https://github.com/acme/app2" };
  it.each([
    ["an unknown field", { ...good, field: "submodule" }],
    ["a missing node", { ...good, node: undefined }],
    ["a non-string path", { ...good, path: 7 }],
    ["an old that is neither text nor null", { ...good, old: { hidden: true } }],
    ["a missing new", { ...good, new: undefined }],
    ["a null entry", null],
  ])("disables Apply when the plan holds a workspace change it can't show: %s", async (_, row) => {
    const outcome = readOutcome(200, { plan: { patch_nodes: ["worker"], workspace_git: [good, row] }, plan_digest: "d" });
    await propose(vi.fn(async () => outcome));
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan-unshowable")).not.toBeNull());
    expect(screen.getByTestId("builder-plan-unshowable").textContent).toBe(
      "This plan changes a workspace source the app can’t display — reload to update.",
    );
    expect(screen.getByTestId("builder-plan-workspace-git-row").textContent).toBe(
      "worker repo: repository https://github.com/acme/app → https://github.com/acme/app2",
    );
    const apply = screen.getByTestId("btn-builder-apply") as HTMLButtonElement;
    expect(apply.disabled).toBe(true);
    expect(apply.title).toBe("This plan changes a workspace source the app can’t display — reload to update.");
  });

  it("says so and disables Apply even when the only workspace change is one it can't show", async () => {
    const outcome = readOutcome(200, { plan: { patch_nodes: ["worker"], workspace_git: [{ ...good, field: "submodule" }] }, plan_digest: "d" });
    await propose(vi.fn(async () => outcome));
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan")).not.toBeNull());
    expect(screen.queryByTestId("builder-plan-workspace-git-row")).toBeNull();
    expect(screen.getByTestId("builder-plan-unshowable")).toBeDefined();
    expect((screen.getByTestId("btn-builder-apply") as HTMLButtonElement).disabled).toBe(true);
  });

  it("keeps Apply enabled when every workspace change is shown, including one that changes nothing", async () => {
    const outcome = readOutcome(200, {
      plan: { patch_nodes: ["worker"], workspace_git: [good, { ...good, new: good.old }] },
      plan_digest: "d",
    });
    await propose(vi.fn(async () => outcome));
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan-workspace-git")).not.toBeNull());
    expect(screen.getAllByTestId("builder-plan-workspace-git-row").map((r) => r.textContent)).toEqual([
      "worker repo: repository https://github.com/acme/app → https://github.com/acme/app2",
      "worker repo: repository https://github.com/acme/app (unchanged)",
    ]);
    expect(screen.queryByTestId("builder-plan-unshowable")).toBeNull();
    expect((screen.getByTestId("btn-builder-apply") as HTMLButtonElement).disabled).toBe(false);
  });

  it("names the host, escapes a bidi override and disables Apply, so the URL can't pass as another", async () => {
    const outcome = readOutcome(200, {
      plan: {
        patch_nodes: ["worker"],
        workspace_git: [{ ...good, new: "https://evil.test/\u202Etig.leehw/1irdnagroM/moc.buhtig//" }],
      },
      plan_digest: "d",
    });
    await propose(vi.fn(async () => outcome));
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan-workspace-git-host")).not.toBeNull());
    const block = screen.getByTestId("builder-plan-workspace-git");
    expect(screen.getByTestId("builder-plan-workspace-git-host").textContent).toBe("repository host: github.com → evil.test");
    expect(block.textContent).not.toContain("\u202E");
    expect(screen.getByTestId("builder-plan-workspace-git-row").textContent).toContain("⟨U+202E⟩");
    expect(block.textContent!.indexOf("repository host:")).toBeLessThan(block.textContent!.indexOf("https://"));
    expect(screen.getByTestId("builder-plan-unshowable")).toBeDefined();
    expect((screen.getByTestId("btn-builder-apply") as HTMLButtonElement).disabled).toBe(true);
  });

  it("shows an unparseable URL as such and disables Apply", async () => {
    const outcome = readOutcome(200, { plan: { patch_nodes: ["worker"], workspace_git: [{ ...good, new: "not a url" }] }, plan_digest: "d" });
    await propose(vi.fn(async () => outcome));
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan-workspace-git-host")).not.toBeNull());
    expect(screen.getByTestId("builder-plan-workspace-git-host").textContent).toBe("repository host: github.com → unparseable URL");
    expect(screen.getByTestId("builder-plan-workspace-git-row").textContent).toBe(
      "worker repo: repository https://github.com/acme/app → not a url",
    );
    expect(screen.getByTestId("builder-plan-unshowable")).toBeDefined();
    expect((screen.getByTestId("btn-builder-apply") as HTMLButtonElement).disabled).toBe(true);
  });

  it("shows both of two entries the server sent with the same node, path and field", async () => {
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    const outcome = readOutcome(200, {
      plan: { patch_nodes: ["worker"], workspace_git: [good, { ...good, new: "https://evil.test/app" }] },
      plan_digest: "d",
    });
    await propose(vi.fn(async () => outcome));
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan-workspace-git")).not.toBeNull());
    expect(screen.getAllByTestId("builder-plan-workspace-git-row").map((r) => r.textContent)).toEqual([
      "worker repo: repository https://github.com/acme/app → https://github.com/acme/app2",
      "worker repo: repository https://github.com/acme/app → https://evil.test/app",
    ]);
    expect(errors.mock.calls.flat().join(" ")).not.toMatch(/same key/);
    errors.mockRestore();
  });

  it("shows no workspace block when no source changes", async () => {
    await propose(vi.fn(async () => plan));
    fireEvent.click(screen.getByTestId("btn-builder-preview"));
    await waitFor(() => expect(screen.queryByTestId("builder-plan")).not.toBeNull());
    expect(screen.queryByTestId("builder-plan-workspace-git")).toBeNull();
  });

  /**
   * Improve emits only what changes, and wires existing nodes by the id the builder was shown.
   * Without the board as context every such wire reads as pointing at nothing.
   */
  it("reads an improve proposal against the board it was given", async () => {
    const known = [{ id: "existing-1", name: "pm", type: "agent" as const }];
    const delta = {
      nodes: [
        {
          id: "new-1",
          name: "brief",
          type: "ctx",
          position: { x: 0, y: 0 },
          config: { markdown: "" },
          wires: [{ to: "existing-1", type: "send" }],
        },
      ],
    };
    render(
      <BuilderPanel runner={runnerOf(reply(delta))} applyBoard={vi.fn(async () => plan)} known={known} />,
    );
    fireEvent.change(screen.getByTestId("builder-input"), { target: { value: "add a brief" } });
    fireEvent.click(screen.getByTestId("btn-builder-send"));

    await waitFor(() => expect(screen.queryByTestId("builder-preview")).not.toBeNull());
    expect(screen.queryByTestId("builder-invalid")).toBeNull();
    const wires = screen.getAllByTestId("builder-preview-wire");
    expect(wires).toHaveLength(1);
    expect(wires[0]?.textContent).toMatch(/brief → pm/);
  });

  it("warns about a removal the builder proposed, and about what cannot run", async () => {
    const known = [{ id: "old-1", name: "old-notes", type: "ctx" as const }];
    const withRemoval = {
      nodes: [
        {
          id: "n1",
          name: "worker",
          type: "agent",
          position: { x: 0, y: 0 },
          config: { harness: "codex", system_prompt: "p" },
          wires: [],
        },
      ],
      remove: { nodes: ["old-notes"], wires: [] },
    };
    render(
      <BuilderPanel runner={runnerOf(reply(withRemoval))} applyBoard={vi.fn(async () => plan)} known={known} />,
    );
    fireEvent.change(screen.getByTestId("builder-input"), { target: { value: "swap them" } });
    fireEvent.click(screen.getByTestId("btn-builder-send"));

    await waitFor(() => expect(screen.queryByTestId("builder-preview")).not.toBeNull());
    const warnings = screen.getAllByTestId("builder-warning").map((w) => w.textContent ?? "");
    expect(warnings.some((w) => /would be REMOVED/.test(w))).toBe(true);
    // Verified against the engine: a codex node is refused at creation, not merely idle.
    expect(warnings.some((w) => /codex harness, which the engine refuses/.test(w))).toBe(true);
  });
});
