"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { Button } from "@/components/ui";
import { ALREADY_PARKED, APPLIES_AFTER_TURN, NARROWS_UNKNOWN, PARKING_SHORTLY, STOPPED_PARKED, NARROWED_NOT_CONTAINMENT, STOP_NOW_HINT, envPending, envPendingNarrows } from "@/lib/vault-wire";
import type { WheelNode } from "@/lib/schema";
import { ApiError } from "@/lib/auth";

/**
 * End the in-flight turn with one `POST /interrupt`: the engine parks the agent keeping its session,
 * and the next spawn recomputes the env. Never `/stop`, which would drop the session. The 200 body
 * says whether it parked now or will shortly (the slot was locked); a 409 is a defensive fallback.
 */
export type StopOutcome = "parked" | "parking" | "already_parked";

export async function stopCurrentTurn(agent: { interrupt: () => Promise<{ status: string }> }): Promise<StopOutcome> {
  try {
    const { status } = await agent.interrupt();
    return status === "parked" ? "parked" : "parking";
  } catch (e) {
    if (e instanceof ApiError && e.status === 409) return "already_parked";
    throw e;
  }
}

/** What to tell the operator once Stop now has run. */
export function stopOutcomeMessage(outcome: StopOutcome): string {
  switch (outcome) {
    case "parked":
      return STOPPED_PARKED;
    case "parking":
      return PARKING_SHORTLY;
    case "already_parked":
      return ALREADY_PARKED;
  }
}

/**
 * The agent's vault env changed while it runs. It catches up when the engine parks it after the
 * current turn; Stop now is the operator's immediate option (plan 5afd431). A change that takes
 * something away says plainly that waiting is not containment.
 */
export function EnvPending({
  node,
  onStop,
  testId = "agent-env-pending",
  stopTestId = "btn-env-pending-stop",
}: {
  node: WheelNode;
  onStop: () => void;
  testId?: string;
  stopTestId?: string;
}) {
  if (!envPending(node)) return null;
  const narrowing = envPendingNarrows(node);
  const narrows = narrowing === "yes";
  return (
    <div
      className={`flex flex-col gap-2 border px-2.5 py-2 ${narrows ? "border-[var(--danger)]" : "border-rule"}`}
      role="status"
      data-testid={testId}
    >
      {narrows ? (
        <p className="text-micro text-[var(--danger)]" data-testid={`${testId}-narrows`}>
          {NARROWED_NOT_CONTAINMENT}
        </p>
      ) : null}
      {narrowing === "unknown" ? (
        <p className="text-micro text-ink-dim" data-testid={`${testId}-narrows-unknown`}>
          {NARROWS_UNKNOWN}
        </p>
      ) : null}
      <div className="flex items-center justify-between gap-2">
        <p className="text-micro text-ink">
          {APPLIES_AFTER_TURN} {STOP_NOW_HINT}
        </p>
        <Button size="sm" tone={narrows ? "danger" : undefined} data-testid={stopTestId} onClick={onStop}>
          Stop now
        </Button>
      </div>
    </div>
  );
}
