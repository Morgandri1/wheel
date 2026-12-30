// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { EnvPending, stopCurrentTurn, stopOutcomeMessage, stopTurnAndReport } from "./env-pending";
import { toast, toastError } from "@/components/ui/toast";
import { ApiError } from "@/lib/auth";
import type { WheelNode } from "@/lib/schema";

vi.mock("@/components/ui/toast", () => ({ toast: vi.fn(), toastError: vi.fn() }));

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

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
      "A key was removed, its value changed, or a wire narrowed, but this agent keeps the old values until its current turn ends, which can take hours. That is not containment: it may already have copied them.",
    );
  });

  it("is absent when the engine reports nothing pending", () => {
    render(<EnvPending node={agent({ status: "running" })} onStop={vi.fn()} />);
    expect(screen.queryByTestId("agent-env-pending")).toBeNull();
  });
});


describe("whether the pending change takes something away", () => {
  const UNKNOWN = "If a key was removed, changed or no longer wired, this agent keeps the old value until it parks.";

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

  it.each(["starting", "running"])("says a killed turn restarted with the new environment (%s, interrupted)", async (status) => {
    const outcome = await stopCurrentTurn({ interrupt: vi.fn().mockResolvedValue({ status, interrupted: true }) });
    expect(outcome).toBe("restarted");
    expect(stopOutcomeMessage(outcome)).toBe("Stopped; restarted with the new environment for queued messages.");
  });

  it("says plainly when nothing was running, so the old environment stays until it parks", async () => {
    const outcome = await stopCurrentTurn({ interrupt: vi.fn().mockResolvedValue({ status: "idle", interrupted: false }) });
    expect(outcome).toBe("nothing_to_stop");
    expect(stopOutcomeMessage(outcome)).toBe("Nothing was running to stop; it keeps the old environment until it parks.");
    expect(stopOutcomeMessage(outcome, "yes")).toBe(
      "Nothing was running to stop; it keeps the old environment until it parks. To cut it off now, use Stop (ends the session).",
    );
  });

  it.each(["idle", "running", "starting"])(
    "without the engine saying whether a turn was killed (%s), words it to be true either way",
    async (status) => {
      const outcome = await stopCurrentTurn({ interrupt: vi.fn().mockResolvedValue({ status }) });
      expect(outcome).toBe("not_parked");
      expect(stopOutcomeMessage(outcome)).toBe(
        "If a turn was running it was stopped and restarts with the new environment; otherwise the agent keeps the old environment until it parks.",
      );
    },
  );

  it("names Stop as the cutoff when the change took something away, or the engine can't say", () => {
    const cutOff = "To cut it off now, use Stop (ends the session).";
    expect(stopOutcomeMessage("not_parked", "yes")).toContain(cutOff);
    expect(stopOutcomeMessage("not_parked", "unknown")).toContain(cutOff);
    expect(stopOutcomeMessage("not_parked", "no")).not.toContain(cutOff);
    expect(stopOutcomeMessage("parked", "yes")).toBe("Stopped; it resumes with the new environment.");
    expect(stopOutcomeMessage("restarted", "yes")).toBe("Stopped; restarted with the new environment for queued messages.");
  });

  it("trusts a parked answer over anything else", async () => {
    const outcome = await stopCurrentTurn({ interrupt: vi.fn().mockResolvedValue({ status: "parked", interrupted: false }) });
    expect(outcome).toBe("parked");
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

describe("Stop now from any panel (agent inspector and wire inspector share it)", () => {
  const engine = (agentActions: { interrupt: ReturnType<typeof vi.fn>; stop: ReturnType<typeof vi.fn> }) => ({
    agent: vi.fn(() => agentActions),
  });

  it("sends one interrupt to that agent, never /stop, which would drop the session", async () => {
    const actions = { interrupt: vi.fn().mockResolvedValue({ status: "parked" }), stop: vi.fn() };
    const api = engine(actions);
    const onChanged = vi.fn();
    await stopTurnAndReport(api as never, agent({ status: "running", env_pending: true }), onChanged);
    expect(api.agent).toHaveBeenCalledWith("a");
    expect(actions.interrupt).toHaveBeenCalledOnce();
    expect(actions.stop).not.toHaveBeenCalled();
    expect(toast).toHaveBeenCalledWith("Stopped; it resumes with the new environment.");
    expect(onChanged).toHaveBeenCalledOnce();
  });

  it("names Stop in the toast when the agent may keep narrowed values", async () => {
    const actions = { interrupt: vi.fn().mockResolvedValue({ status: "idle", interrupted: false }), stop: vi.fn() };
    await stopTurnAndReport(engine(actions) as never, agent({ status: "idle", env_pending: true, env_pending_narrows: true }), vi.fn());
    expect(vi.mocked(toast).mock.calls[0]![0]).toContain("To cut it off now, use Stop (ends the session).");
  });

  it("reports a failed interrupt and leaves the board as it was", async () => {
    const failure = new Error("offline");
    const actions = { interrupt: vi.fn().mockRejectedValue(failure), stop: vi.fn() };
    const onChanged = vi.fn();
    await stopTurnAndReport(engine(actions) as never, agent({ status: "running", env_pending: true }), onChanged);
    expect(toastError).toHaveBeenCalledWith(failure, "Couldn't stop the current turn.");
    expect(onChanged).not.toHaveBeenCalled();
    expect(actions.stop).not.toHaveBeenCalled();
  });
});
