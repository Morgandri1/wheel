// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { Inspector } from "@/components/inspector";
import { PanelBoundary } from "@/components/inspector/panel-boundary";
import type { EngineApi } from "@/lib/api";
import type { NodeType, Project, WheelNode } from "@/lib/schema";

/**
 * Every inspector, against the shapes the ENGINE actually sends.
 *
 * The endpoint panel took the whole board down in production because `Board.project` was typed as
 * a full `Project` while the engine sends `{id}` alone, so `project.capabilities.http` threw. The
 * fixtures here are copied from a live `GET /v1/board` — `state: null`, `auth` present, no wires —
 * rather than invented, because inventing them is what let the bug through in the first place.
 */

const project: Project = {
  id: "p1",
  owner_id: "u1",
  name: "orbit",
  capabilities: { http: false },
  status: "running",
  created_at: "2026-09-06T04:21:24Z",
  updated_at: "2026-09-06T04:21:25Z",
  ingress_base_url: "https://api.example.test/p/p1",
};

/** Config exactly as the live engine returned it for each type. */
const CONFIGS: Record<NodeType, unknown> = {
  agent: { harness: "claude", system_prompt: "", run_on_startup: false, ephemeral_context: false },
  ctx: { markdown: "# hi" },
  table: { columns: [{ name: "claim", type: "text" }] },
  endpoint: { method: "POST", path: "/hook", response_mode: "ack", auth: { mode: "none" } },
  script: { language: "python", source: "print(1)" },
  mcp: { transport: "stdio", command: "echo" },
  vault: { keys: ["ANTHROPIC_API_KEY"] },
  chest: {},
  tool: { kind: "http", base_url: "https://example.test", operations: [], source: { format: "manual", raw: "", imported_at: "2026-09-06T04:21:24Z" } },
  extension: { extension: "wheel.std", kind: "loop", version: 1, settings: {} },
};

const NODE_TYPES = Object.keys(CONFIGS) as NodeType[];

function node(type: NodeType): WheelNode {
  return {
    id: `n-${type}`,
    name: `a-${type}`,
    type,
    position: { x: 0, y: 0 },
    wires: [],
    // The engine sends null for every non-agent type, and the UI must not assume an object.
    state: null,
    config: CONFIGS[type],
  } as WheelNode;
}

// Every method a panel might reach for. A missing one throws inside render, which the boundary
// would then catch — turning "the panel works" into "the boundary works" without saying so.
const api = {
  agent: () => ({
    authStatus: vi.fn().mockResolvedValue({ authenticated: false, mode: null }),
    authBegin: vi.fn(),
    authComplete: vi.fn(),
    start: vi.fn(), stop: vi.fn(), restart: vi.fn(), clear: vi.fn(),
    log: vi.fn().mockResolvedValue({ lines: [] }),
  }),
  table: () => ({
    rows: vi.fn().mockResolvedValue({ rows: [], total: 0 }),
    query: vi.fn().mockResolvedValue({ columns: [], rows: [] }),
  }),
  chest: () => ({
    ls: vi.fn().mockResolvedValue({ entries: [] }),
    get: vi.fn(),
    put: vi.fn(),
    remove: vi.fn(),
  }),
  tools: {
    preview: vi.fn().mockResolvedValue({ operations: [], format: "openapi" }),
    reimport: vi.fn().mockResolvedValue({ operations: [], added: [], removed: [], kept: [] }),
    ops: vi.fn().mockResolvedValue({ operations: [] }),
    call: vi.fn(),
  },
  patchNode: vi.fn(),
  deleteNode: vi.fn(),
  putSecret: vi.fn(),
} as unknown as EngineApi;

afterEach(cleanup);

function renderInspector(n: WheelNode, p: Project = project) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <Inspector node={n} nodes={[n]} project={p} api={api} projectId="p1" onChanged={() => {}} />
    </QueryClientProvider>,
  );
}

describe("every inspector renders the engine's real shapes", () => {
  it.each(NODE_TYPES)("renders the %s panel without crashing", (type) => {
    renderInspector(node(type));
    // The header proves the panel mounted rather than the boundary catching a throw.
    expect(screen.getByText(`a-${type}`)).toBeDefined();
    expect(screen.queryByTestId("inspector-panel-error")).toBeNull();
  });
});

describe("the extension panel, specifically", () => {
  // wow-agent-brief.md #9, step 1: nothing is editable here, so this just has to show the node's
  // extension and kind and not fall into the chest panel's "Blob store" catch-all.
  it("shows the node's extension and kind, not the chest fallback", () => {
    renderInspector(node("extension"));
    expect(screen.getByTestId("extension-id").textContent).toBe("wheel.std");
    expect(screen.getByTestId("extension-kind").textContent).toBe("loop (v1)");
  });
});

describe("the endpoint panel, specifically", () => {
  // The production crash: the engine's board carries only {id}, so anything reading
  // capabilities.http off it threw and unmounted the board.
  it("survives a project with no capabilities at all", () => {
    const partial = { id: "p1" } as unknown as Project;
    renderInspector(node("endpoint"), partial);
    expect(screen.queryByTestId("inspector-panel-error")).toBeNull();
    // With capabilities absent we must claim the URL is NOT reachable, never that it is.
    expect(screen.getByTestId("endpoint-http-off")).toBeDefined();
  });

  // The API sends ingress_base_url as "" until the project starts, and the browser no longer knows
  // any API address to build one from. A bare "/hook" looks and copies like a URL and goes nowhere,
  // so until the API names the URL, the panel says so instead of guessing.
  it("never shows a bare path as the public URL before the project has started", () => {
    renderInspector(node("endpoint"), { ...project, ingress_base_url: "" });
    expect(screen.queryByTestId("inspector-endpoint-url")).toBeNull();
    expect(screen.getByTestId("inspector-endpoint-url-pending").textContent).toMatch(/once the project has started/i);
  });

  it("prefers the API's ingress URL once it has one", () => {
    renderInspector(node("endpoint"));
    expect(screen.getByTestId("inspector-endpoint-url").textContent).toBe(
      "https://api.example.test/p/p1/hook",
    );
  });

  it("says the URL is off when http is disabled", () => {
    renderInspector(node("endpoint"));
    expect(screen.getByTestId("endpoint-http-off")).toBeDefined();
  });
});

describe("the agent panel's budget usage (wow-agent-brief.md #6)", () => {
  function agentWithState(state: Record<string, unknown> | null): WheelNode {
    return { ...node("agent"), state } as WheelNode;
  }

  it("shows nothing when the agent has no budget configured", () => {
    renderInspector(agentWithState({ kind: "agent", status: "idle" }));
    expect(screen.queryByTestId("agent-budget-usage")).toBeNull();
  });

  it("shows spend against the ceiling once SDK's budget_status is present", () => {
    renderInspector(
      agentWithState({
        kind: "agent",
        status: "idle",
        spend: { turns: 3, usd: 0 },
        budget_status: { max_turns: 10, pct_of_max_turns: 30 },
      }),
    );
    expect(screen.getByTestId("agent-budget-usage-turns").textContent).toBe("3 / 10 turns");
  });

  it("colours a near-limit line as a warning", () => {
    renderInspector(
      agentWithState({
        kind: "agent",
        status: "idle",
        spend: { turns: 9, usd: 0 },
        budget_status: { max_turns: 10, pct_of_max_turns: 90 },
      }),
    );
    expect(screen.getByTestId("agent-budget-usage-turns").style.color).toBe("var(--danger)");
  });
});

describe("PanelBoundary", () => {
  function Boom(): React.ReactNode {
    throw new Error("field went missing");
  }

  it("keeps a broken panel from taking the board down", () => {
    // React logs the caught error; silence it so a passing test does not read like a failing one.
    const spy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(
      <PanelBoundary nodeName="hook">
        <Boom />
      </PanelBoundary>,
    );
    expect(screen.getByTestId("inspector-panel-error")).toBeDefined();
    expect(screen.getByText(/field went missing/)).toBeDefined();
    spy.mockRestore();
  });
});

describe("the agent panel's script permission (may_write_scripts)", () => {
  const admin = { ...project, tier: "admin" } as Project;

  it("saves true when an Admin turns it on", () => {
    vi.mocked(api.patchNode).mockClear().mockResolvedValue(undefined as never);
    renderInspector(node("agent"), admin);
    fireEvent.click(screen.getByTestId("inspector-agent-may-write-scripts"));
    expect(api.patchNode).toHaveBeenCalledWith("n-agent", { config: expect.objectContaining({ may_write_scripts: true }) });
  });

  it("omits the field when an Admin turns it off, as the engine does for false", () => {
    vi.mocked(api.patchNode).mockClear().mockResolvedValue(undefined as never);
    const on = { ...node("agent"), config: { ...(CONFIGS.agent as object), may_write_scripts: true } } as WheelNode;
    renderInspector(on, admin);
    fireEvent.click(screen.getByTestId("inspector-agent-may-write-scripts"));
    const sent = vi.mocked(api.patchNode).mock.calls[0]![1] as { config: Record<string, unknown> };
    expect(sent.config.may_write_scripts).toBeUndefined();
  });

  it("is not offered as a toggle without a tier", () => {
    renderInspector(node("agent"));
    expect(screen.queryByTestId("inspector-agent-may-write-scripts")).toBeNull();
  });
});
