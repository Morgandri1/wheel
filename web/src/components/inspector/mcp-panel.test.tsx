// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";
import { McpPanel } from "./mcp-panel";
import type { EngineApi } from "@/lib/api";
import type { McpNode } from "@/lib/schema";

vi.mock("@/components/ui/toast", () => ({ toast: vi.fn(), toastError: vi.fn() }));
afterEach(cleanup);

const node: McpNode = {
  id: "mcp",
  name: "tools",
  type: "mcp",
  position: { x: 0, y: 0 },
  config: { transport: "stdio", command: "echo", env: { LOG_LEVEL: "debug" } },
};

/** MCP env reaches the agent and its AI provider, and /v1/board returns it: it is never a secret. */
describe("the MCP environment field", () => {
  it("says who can read it and that it is not a secret store", () => {
    render(<McpPanel node={node} api={{} as EngineApi} onChanged={vi.fn()} />);
    const field = screen.getByLabelText("Environment — readable by the agent and the AI provider");
    expect(field.getAttribute("data-testid")).toBe("inspector-mcp-env");
    expect(screen.getByText(/Not a secret store: values are visible on the board and readable by the agent and its AI provider\. Keep secrets in a vault node and use them through a tool node, which never shows them to the agent\./)).toBeTruthy();
  });
});
