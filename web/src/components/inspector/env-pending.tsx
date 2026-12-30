"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { Button } from "@/components/ui";
import { toast, toastError } from "@/components/ui/toast";
import type { EngineApi } from "@/lib/api";
import {
  ALREADY_PARKED,
  APPLIES_AFTER_TURN,
  CUT_OFF_WITH_STOP,
  MAYBE_OLD_ENV,
  NARROWS_UNKNOWN,
  NOTHING_TO_STOP,
  RESTARTED_NEW_ENV,
  NARROWED_NOT_CONTAINMENT,
  STOP_NOW_HINT,
  STOPPED_PARKED,
  envPending,
  envPendingNarrows,
} from "@/lib/vault-wire";
import type { WheelNode } from "@/lib/schema";
import { ApiError } from "@/lib/auth";

/**
 * End the in-flight turn with one `POST /interrupt`: the engine parks the agent keeping its session,
 * and the next spawn recomputes the env. Never `/stop`, which would drop the session. Anything but
 * `parked` is either a killed turn already respawned for queued messages (new env) or no turn at
 * all (old env until it parks); `interrupted`, when the engine sends it, says which. Without it the
 * wording has to be true for both. A 409 is a defensive fallback.
 */
export type StopOutcome = "parked" | "restarted" | "nothing_to_stop" | "not_parked" | "already_parked";

export async function stopCurrentTurn(agent: {
  interrupt: () => Promise<{ status: string; interrupted?: boolean }>;
}): Promise<StopOutcome> {
  try {
    const { status, interrupted } = await agent.interrupt();
    if (status === "parked") return "parked";
    if (interrupted === true) return "restarted";
    return interrupted === false ? "nothing_to_stop" : "not_parked";
  } catch (e) {
    if (e instanceof ApiError && e.status === 409) return "already_parked";
    throw e;
  }
}

/** Stop now for `node` from any panel: one interrupt, then the outcome as a toast and a board refresh. */
export function stopTurnAndReport(api: Pick<EngineApi, "agent">, node: WheelNode, onChanged: () => void): Promise<void> {
  return stopCurrentTurn(api.agent(node.id)).then(
    (outcome) => {
      toast(stopOutcomeMessage(outcome, envPendingNarrows(node)));
      onChanged();
    },
    (e: unknown) => toastError(e, "Couldn't stop the current turn."),
  );
}

/**
 * What to tell the operator once Stop now has run. When the old environment may still be live and
 * the change took something away (or the engine can't say), name Stop as the way to cut it off.
 */
export function stopOutcomeMessage(outcome: StopOutcome, narrowing: "yes" | "no" | "unknown" = "no"): string {
  const withCutOff = (message: string) => (narrowing === "no" ? message : `${message} ${CUT_OFF_WITH_STOP}`);
  switch (outcome) {
    case "parked":
      return STOPPED_PARKED;
    case "restarted":
      return RESTARTED_NEW_ENV;
    case "nothing_to_stop":
      return withCutOff(NOTHING_TO_STOP);
    case "not_parked":
      return withCutOff(MAYBE_OLD_ENV);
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
