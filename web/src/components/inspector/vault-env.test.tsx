// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";
import { VaultEnv } from "./vault-env";
import type { WheelNode } from "@/lib/schema";

afterEach(cleanup);

const creds = { id: "v1", name: "creds", type: "vault", config: { keys: ["CLAUDE_CODE_OAUTH_TOKEN", "PATH"] } } as unknown as WheelNode;
const gh = { id: "v2", name: "gh", type: "vault", config: { keys: ["GITHUB_TOKEN"] } } as unknown as WheelNode;
const withWires = (type: string, wires: unknown[], state: unknown = null) => ({ id: "n", name: "n", type, wires, state }) as unknown as WheelNode;

describe("the environment an agent gets from its vaults", () => {
  it("lists each variable with its vault, key and mode, and says what is skipped and why", () => {
    const agent = withWires("agent", [
      { to: "v1", type: "read" },
      { to: "v2", type: "read", inject: [{ key: "GITHUB_TOKEN", env: "GH_TOKEN" }, { key: "GONE" }] },
    ], {
      kind: "agent",
      status: "idle",
      skipped_env: [
        { vault: "creds", key: "PATH", reason: "reserved" },
        { vault: "gh", key: "GONE", reason: "missing" },
      ],
    });
    render(<VaultEnv node={agent} nodes={[agent, creds, gh]} />);
    expect(screen.getByTestId("vault-env-CLAUDE_CODE_OAUTH_TOKEN").textContent).toContain("creds/CLAUDE_CODE_OAUTH_TOKEN · read");
    expect(screen.getByTestId("vault-env-PATH").textContent).toContain("skipped: reserved name");
    expect(screen.getByTestId("vault-env-GH_TOKEN").textContent).toContain("gh/GITHUB_TOKEN · inject");
    expect(screen.getByTestId("vault-env-GONE").textContent).toContain("skipped: not in the vault");
  });

  it("says who else on the board can read an injected value until per-node isolation lands", () => {
    const agent = withWires("agent", [{ to: "v2", type: "read" }]);
    render(<VaultEnv node={agent} nodes={[agent, gh]} />);
    expect(screen.getByTestId("vault-env").textContent).toContain(
      "Each injected value is shared per project: other agents, scripts and MCP servers on this board can read it until per-node isolation lands.",
    );
    expect(screen.queryByText("Values are masked from callers that can't read them.")).toBeNull();
  });

  it("tells a script's reader that its values are masked from callers that can't read them", () => {
    const script = withWires("script", [{ to: "v2", type: "read" }]);
    render(<VaultEnv node={script} nodes={[script, gh]} />);
    expect(screen.getByText("Values are masked from callers that can't read them.")).toBeTruthy();
  });

  it("is absent when no vault gives the node anything", () => {
    const agent = withWires("agent", [{ to: "v2", type: "read", inject: [] }]);
    render(<VaultEnv node={agent} nodes={[agent, gh]} />);
    expect(screen.queryByTestId("vault-env")).toBeNull();
  });
});
