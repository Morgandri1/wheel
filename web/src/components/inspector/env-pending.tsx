"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { Button } from "@/components/ui";
import { APPLIES_AFTER_TURN, STOP_NOW_HINT, envPending } from "@/lib/vault-wire";
import type { WheelNode } from "@/lib/schema";

/**
 * The agent's vault env changed while it runs. It catches up when the engine parks it after the
 * current turn; Stop is the operator's immediate option (plan 5afd431).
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
  return (
    <div className="flex items-center justify-between gap-2 border border-rule px-2.5 py-2" role="status" data-testid={testId}>
      <p className="text-micro text-ink">
        {APPLIES_AFTER_TURN} {STOP_NOW_HINT}
      </p>
      <Button size="sm" data-testid={stopTestId} onClick={onStop}>
        Stop
      </Button>
    </div>
  );
}
