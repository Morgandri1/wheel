// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { WireInspector } from "./wire-inspector";
import { ApiError } from "@/lib/auth";
import type { InjectKey, WheelNode, Wire } from "@/lib/schema";

const toast = vi.hoisted(() => vi.fn());
vi.mock("@/components/ui/toast", () => ({ toast, toastError: vi.fn() }));
afterEach(() => {
  cleanup();
  toast.mockReset();
});

const node = (type: string, name = type) => ({ id: name, name, type }) as WheelNode;
const vault = (keys: string[]) => ({ id: "v", name: "keys", type: "vault", config: { keys } }) as unknown as WheelNode;
const KEYS = ["CLAUDE_CODE_OAUTH_TOKEN", "GITHUB_TOKEN", "PATH"];
const READ: Wire = { to: "v", type: "read" };
const injecting = (inject: InjectKey[]): Wire => ({ to: "v", type: "read", inject });

function show({
  from = node("agent", "builder"),
  to = vault(KEYS),
  wire = READ,
  tier = "admin",
  onSetInject = vi.fn().mockResolvedValue(undefined),
  onWireGone = vi.fn(),
  api = { agent: vi.fn(() => ({ interrupt: vi.fn().mockResolvedValue({ status: "parked" }), stop: vi.fn() })) },
  onAgentStopped = vi.fn(),
}: {
  from?: WheelNode;
  to?: WheelNode;
  wire?: Wire;
  tier?: string;
  onSetInject?: ReturnType<typeof vi.fn>;
  onWireGone?: ReturnType<typeof vi.fn>;
  api?: { agent: ReturnType<typeof vi.fn> };
  onAgentStopped?: ReturnType<typeof vi.fn>;
} = {}) {
  render(
    <WireInspector
      from={from}
      to={to}
      wire={wire}
      tier={tier}
      onSetInject={onSetInject}
      onWireGone={onWireGone}
      api={api as never}
      onAgentStopped={onAgentStopped}
    />,
  );
  return { onSetInject, onWireGone, onAgentStopped };
}

const wording = () => screen.getByTestId("wire-mode-wording").textContent;

describe("a vault wire in read mode", () => {
  it("says the agent reads every value, and names reserved keys skipped at spawn", () => {
    show();
    expect(wording()).toContain("This agent can read every value in this vault");
    expect(screen.getByTestId("wire-mode-read").getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByTestId("wire-reserved-skipped").textContent).toBe("Would be skipped at spawn: reserved name PATH");
  });

  it("switches to inject directly, with the inference keys the vault holds pre-selected", async () => {
    const { onSetInject } = show();
    fireEvent.click(screen.getByTestId("wire-mode-inject"));
    await waitFor(() => expect(onSetInject).toHaveBeenCalledWith([{ key: "CLAUDE_CODE_OAUTH_TOKEN" }]));
  });
});

describe("a vault wire in inject mode", () => {
  it("says only the selected values reach the environment, and ticks the selected keys", () => {
    show({ wire: injecting([{ key: "GITHUB_TOKEN", env: "GH_TOKEN" }]) });
    expect(wording()).toContain("Only the selected values are put in this agent's environment");
    expect((screen.getByTestId("inject-key-GITHUB_TOKEN") as HTMLInputElement).checked).toBe(true);
    expect((screen.getByTestId("inject-key-PATH") as HTMLInputElement).checked).toBe(false);
    expect((screen.getByTestId("inject-env-GITHUB_TOKEN") as HTMLInputElement).value).toBe("GH_TOKEN");
  });

  it("suggests a tool or script for keys that are not inference credentials, on an agent wire", () => {
    show({ wire: injecting([]) });
    expect(screen.getAllByText("Give this secret to a tool or script instead.")).toHaveLength(2);
  });

  it("marks a selected key the vault no longer holds", () => {
    show({ wire: injecting([{ key: "GONE" }]) });
    expect(screen.getByText("Would be skipped at spawn: not in the vault")).toBeTruthy();
  });

  it("saves a new selection with its env names, only once something changed", async () => {
    const { onSetInject } = show({ wire: injecting([{ key: "CLAUDE_CODE_OAUTH_TOKEN" }]) });
    const save = screen.getByTestId("btn-inject-save") as HTMLButtonElement;
    expect(save.disabled).toBe(true);
    fireEvent.click(screen.getByTestId("inject-key-GITHUB_TOKEN"));
    fireEvent.change(screen.getByTestId("inject-env-GITHUB_TOKEN"), { target: { value: "GH_TOKEN" } });
    fireEvent.click(save);
    await waitFor(() =>
      expect(onSetInject).toHaveBeenCalledWith([{ key: "CLAUDE_CODE_OAUTH_TOKEN" }, { key: "GITHUB_TOKEN", env: "GH_TOKEN" }]),
    );
  });

  it("will not save a reserved or malformed env name, and says why", () => {
    show({ wire: injecting([{ key: "GITHUB_TOKEN" }]) });
    fireEvent.change(screen.getByTestId("inject-env-GITHUB_TOKEN"), { target: { value: "LD_PRELOAD" } });
    expect(screen.getByText("LD_PRELOAD is reserved: it changes how a process loads code or configuration.")).toBeTruthy();
    expect((screen.getByTestId("btn-inject-save") as HTMLButtonElement).disabled).toBe(true);
  });

  it("shows the engine's refusal in its own words, beside the picker", async () => {
    const refuse = vi.fn().mockRejectedValue(new ApiError(409, "env_name_taken", "GH_TOKEN already comes from vault other"));
    show({ wire: injecting([{ key: "GITHUB_TOKEN" }]), onSetInject: refuse });
    fireEvent.change(screen.getByTestId("inject-env-GITHUB_TOKEN"), { target: { value: "GH_TOKEN" } });
    fireEvent.click(screen.getByTestId("btn-inject-save"));
    await waitFor(() => expect(screen.getByTestId("wire-mode-refusal").textContent).toBe("GH_TOKEN already comes from vault other"));
  });

  it("asks before going back to read, naming what becomes readable, and can be cancelled", async () => {
    const { onSetInject } = show({ wire: injecting([]) });
    fireEvent.click(screen.getByTestId("wire-mode-read"));
    expect(screen.getByTestId("confirm-wire-read").textContent).toContain(
      "Every key in this vault becomes readable by the agent and its AI provider.",
    );
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(screen.queryByTestId("confirm-wire-read")).toBeNull();
    fireEvent.click(screen.getByTestId("wire-mode-read"));
    fireEvent.click(screen.getByTestId("btn-confirm-wire-read"));
    await waitFor(() => expect(onSetInject).toHaveBeenCalledWith(null));
    expect(onSetInject).toHaveBeenCalledOnce();
  });
});

describe("a wire the engine no longer has", () => {
  it.each(["wire_not_found", "wire_exists"])("says it was removed and hands back to the board on %s", async (code) => {
    const gone = vi.fn().mockRejectedValue(new ApiError(code === "wire_exists" ? 409 : 404, code, "gone"));
    const { onWireGone } = show({ onSetInject: gone });
    fireEvent.click(screen.getByTestId("wire-mode-inject"));
    await waitFor(() => expect(onWireGone).toHaveBeenCalledOnce());
    expect(toast).toHaveBeenCalledWith("This wire was removed.");
    expect(screen.queryByTestId("wire-mode-refusal")).toBeNull();
  });
});

describe("other kinds of vault wire", () => {
  it("offers a tool no env names, and goes back to read without the warning", async () => {
    const { onSetInject } = show({ from: node("tool", "gh-api"), wire: injecting([{ key: "GITHUB_TOKEN" }]) });
    expect(wording()).toBe("This tool's vault fills may name only the selected keys.");
    expect(screen.queryByTestId("inject-env-GITHUB_TOKEN")).toBeNull();
    expect(screen.queryByText("Give this secret to a tool or script instead.")).toBeNull();
    fireEvent.click(screen.getByTestId("wire-mode-read"));
    expect(screen.queryByTestId("confirm-wire-read")).toBeNull();
    await waitFor(() => expect(onSetInject).toHaveBeenCalledWith(null));
  });

  it("is inject only for an MCP server, labelled as waiting for MCP attachment", () => {
    show({ from: node("mcp", "files"), wire: injecting([]) });
    expect(screen.getByTestId("wire-mode-mcp").textContent).toBe("Inject only. Used once MCP servers are attached.");
    expect(screen.queryByTestId("wire-mode-read")).toBeNull();
  });
});

describe("who may change it", () => {
  it.each(["prompter", "guest", ""])("is not %j", (tier) => {
    show({ tier, wire: injecting([{ key: "GITHUB_TOKEN" }]) });
    expect((screen.getByTestId("wire-mode-read") as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByTestId("inject-key-PATH") as HTMLInputElement).disabled).toBe(true);
    expect(screen.queryByTestId("btn-inject-save")).toBeNull();
    expect(screen.getByText("Only an Admin can change how this vault is wired.")).toBeTruthy();
  });
});

it("says nothing about modes on a wire that is not a vault wire", () => {
  show({ to: node("ctx", "notes"), wire: { to: "notes", type: "read" } });
  expect(screen.getByTestId("wire-inspector").textContent).toContain("builder → notes");
  expect(screen.queryByTestId("wire-mode-wording")).toBeNull();
});

describe("a change made while the agent runs", () => {
  it("says it applies after the current turn, with Stop beside it, while the engine reports env_pending", async () => {
    const pending = { ...node("agent", "builder"), state: { kind: "agent", status: "running", env_pending: true } } as unknown as WheelNode;
    const { onAgentStopped } = show({ from: pending, wire: injecting([]) });
    expect(screen.getByTestId("wire-env-pending").textContent).toContain(
      "Applies after the current turn: the agent keeps its old environment until the engine parks it.",
    );
    fireEvent.click(screen.getByTestId("btn-wire-env-pending-stop"));
    await waitFor(() => expect(onAgentStopped).toHaveBeenCalledOnce());
  });

  it.each([
    ["narrowed", { env_pending_narrows: true }],
    ["unknown (older engine)", {}],
  ])("Stop now is one interrupt to the wire's agent, never /stop, and names Stop when %s", async (_, narrows) => {
    const narrowing = {
      ...node("agent", "builder"),
      state: { kind: "agent", status: "idle", env_pending: true, ...narrows },
    } as unknown as WheelNode;
    const actions = { interrupt: vi.fn().mockResolvedValue({ status: "idle" }), stop: vi.fn() };
    const api = { agent: vi.fn(() => actions) };
    show({ from: narrowing, wire: injecting([]), api });
    fireEvent.click(screen.getByTestId("btn-wire-env-pending-stop"));
    await waitFor(() => expect(toast).toHaveBeenCalledOnce());
    expect(api.agent).toHaveBeenCalledWith("builder");
    expect(actions.interrupt).toHaveBeenCalledOnce();
    expect(actions.stop).not.toHaveBeenCalled();
    expect(toast.mock.calls[0]![0]).toContain("To cut it off now, use Stop (ends the session).");
  });

  it("says nothing once it has applied", () => {
    show({ wire: injecting([]) });
    expect(screen.queryByTestId("wire-env-pending")).toBeNull();
  });
});
