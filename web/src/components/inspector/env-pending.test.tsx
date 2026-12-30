// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { EnvPending, stopNow } from "./env-pending";
import type { WheelNode } from "@/lib/schema";

afterEach(cleanup);

const agent = (state: object) => ({ id: "a", name: "worker", type: "agent", state: { kind: "agent", ...state } }) as unknown as WheelNode;

describe("an agent whose vault env changed while it runs", () => {
  it("says it applies after the current turn and offers Stop now as the immediate option", () => {
    const onStop = vi.fn();
    render(<EnvPending node={agent({ status: "running", env_pending: true })} onStop={onStop} />);
    expect(screen.getByTestId("agent-env-pending").textContent).toContain(
      "Applies after the current turn: the agent keeps its old environment until the engine parks it.",
    );
    expect(screen.getByTestId("btn-env-pending-stop").textContent).toBe("Stop now");
    expect(screen.getByTestId("agent-env-pending").textContent).toContain(
      "Stop now interrupts the current turn and stops the agent; it gets the new environment when it next starts.",
    );
    expect(screen.queryByTestId("agent-env-pending-narrows")).toBeNull();
    fireEvent.click(screen.getByTestId("btn-env-pending-stop"));
    expect(onStop).toHaveBeenCalledOnce();
  });

  it("says plainly that a removal or narrowing is not contained by waiting", () => {
    render(<EnvPending node={agent({ status: "running", env_pending: true, env_pending_narrows: true })} onStop={vi.fn()} />);
    expect(screen.getByTestId("agent-env-pending-narrows").textContent).toBe(
      "A key was removed or a wire narrowed, but this agent keeps the old values until its current turn ends, which can take hours. That is not containment: it may already have copied them.",
    );
  });

  it("is absent when the engine reports nothing pending", () => {
    render(<EnvPending node={agent({ status: "running" })} onStop={vi.fn()} />);
    expect(screen.queryByTestId("agent-env-pending")).toBeNull();
  });
});

describe("Stop now", () => {
  it("interrupts the turn, then stops", async () => {
    const calls: string[] = [];
    await stopNow({
      interrupt: async () => void calls.push("interrupt"),
      stop: async () => void calls.push("stop"),
    });
    expect(calls).toEqual(["interrupt", "stop"]);
  });

  it("still stops when there is no turn to interrupt", async () => {
    const stop = vi.fn().mockResolvedValue(undefined);
    await stopNow({ interrupt: vi.fn().mockRejectedValue(new Error("no turn in flight")), stop });
    expect(stop).toHaveBeenCalledOnce();
  });

  it("reports a failed stop to the caller", async () => {
    const failure = new Error("engine unreachable");
    await expect(stopNow({ interrupt: vi.fn().mockResolvedValue(undefined), stop: vi.fn().mockRejectedValue(failure) })).rejects.toBe(failure);
  });
});
