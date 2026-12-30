"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { Button } from "@/components/ui";
import { APPLIES_AFTER_TURN, NARROWED_NOT_CONTAINMENT, STOP_NOW_HINT, envPending, envPendingNarrows } from "@/lib/vault-wire";
import type { WheelNode } from "@/lib/schema";

/** The two engine actions "Stop now" needs. */
export interface StoppableAgent {
  interrupt: () => Promise<void>;
  stop: () => Promise<void>;
}

/**
 * Interrupt the in-flight turn, then stop. A failed interrupt (no turn in flight, or an engine
 * without the route) must not keep the agent running on its old environment, so stop runs
 * regardless; only stop's own failure reaches the caller.
 */
export async function stopNow(agent: StoppableAgent): Promise<void> {
  await agent.interrupt().catch(() => undefined);
  await agent.stop();
}

/**
 * The agent's vault env changed while it runs. It catches up when the engine parks it after the
 * current turn; "Stop now" is the operator's immediate option (plan 5afd431). A change that takes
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
  const narrows = envPendingNarrows(node);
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
