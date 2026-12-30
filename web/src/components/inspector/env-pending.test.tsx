// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { EnvPending, stopCurrentTurn, stopOutcomeMessage } from "./env-pending";
import { ApiError } from "@/lib/auth";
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
      "Stop now ends the current turn and parks the agent; it resumes with the new environment.",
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


describe("whether the pending change takes something away", () => {
  const UNKNOWN = "If a key was removed, this agent keeps the old value until it parks.";

  it("says so neutrally while the engine does not report it", () => {
    render(<EnvPending node={agent({ status: "running", env_pending: true })} onStop={vi.fn()} />);
    expect(screen.getByTestId("agent-env-pending-narrows-unknown").textContent).toBe(UNKNOWN);
    expect(screen.queryByTestId("agent-env-pending-narrows")).toBeNull();
  });

  it("says nothing more when the engine reports it does not", () => {
    render(<EnvPending node={agent({ status: "running", env_pending: true, env_pending_narrows: false })} onStop={vi.fn()} />);
    expect(screen.queryByTestId("agent-env-pending-narrows-unknown")).toBeNull();
    expect(screen.queryByTestId("agent-env-pending-narrows")).toBeNull();
  });

  it("warns, and only warns, when the engine reports it does", () => {
    render(<EnvPending node={agent({ status: "running", env_pending: true, env_pending_narrows: true })} onStop={vi.fn()} />);
    expect(screen.getByTestId("agent-env-pending-narrows")).toBeTruthy();
    expect(screen.queryByTestId("agent-env-pending-narrows-unknown")).toBeNull();
  });
});

describe("Stop now", () => {
  it("is one interrupt; a parked answer says it is done", async () => {
    const interrupt = vi.fn().mockResolvedValue({ status: "parked" });
    const outcome = await stopCurrentTurn({ interrupt });
    expect(outcome).toBe("parked");
    expect(interrupt).toHaveBeenCalledOnce();
    expect(stopOutcomeMessage(outcome)).toBe("Stopped; it resumes with the new environment.");
  });

  it.each(["idle", "running", "starting"])("reads a %s answer as a park still on its way", async (status) => {
    const outcome = await stopCurrentTurn({ interrupt: vi.fn().mockResolvedValue({ status }) });
    expect(outcome).toBe("parking");
    expect(stopOutcomeMessage(outcome)).toBe("Parking shortly; it will use the new environment.");
  });

  it("defensively reads a 409 as already parked (the engine answers 200 with nothing in flight)", async () => {
    const interrupt = vi.fn().mockRejectedValue(new ApiError(409, "no_turn", "no turn in flight"));
    const outcome = await stopCurrentTurn({ interrupt });
    expect(outcome).toBe("already_parked");
    expect(stopOutcomeMessage(outcome)).toBe("Already parked; it will use the new environment.");
  });

  it("passes any other failure to the caller", async () => {
    const failure = new ApiError(500, "internal", "boom");
    await expect(stopCurrentTurn({ interrupt: vi.fn().mockRejectedValue(failure) })).rejects.toBe(failure);
    const offline = new Error("offline");
    await expect(stopCurrentTurn({ interrupt: vi.fn().mockRejectedValue(offline) })).rejects.toBe(offline);
  });
});
