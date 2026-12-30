"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { Toggle } from "@/components/ui";
import { tierAtLeast } from "@/lib/tiers";

export const SCRIPT_WRITE_WARNING = "a script can read the project's secrets, and so can any agent allowed to write scripts";

/**
 * `may_write_scripts`: whether this agent may create and edit script source. Offered to Admins
 * only, as a courtesy; the engine decides who may set it.
 */
export function ScriptPermission({
  allowed,
  tier,
  onChange,
}: {
  allowed: boolean;
  tier?: string;
  onChange: (allowed: boolean) => void;
}) {
  return (
    <div className="flex flex-col gap-1.5" data-testid="agent-may-write-scripts">
      {tierAtLeast(tier, "admin") ? (
        <Toggle
          checked={allowed}
          onChange={onChange}
          label="May write scripts"
          hint="Lets this agent create and edit script nodes' source."
          testId="inspector-agent-may-write-scripts"
        />
      ) : (
        <p className="text-micro text-ink-dim" data-testid="agent-may-write-scripts-readonly">
          {allowed ? "May write scripts. Only an Admin can change this." : "May not write scripts. Only an Admin can change this."}
        </p>
      )}
      {allowed ? (
        <p className="text-micro text-[var(--danger)]" role="note" data-testid="agent-may-write-scripts-warning">
          Warning: {SCRIPT_WRITE_WARNING}
        </p>
      ) : null}
    </div>
  );
}
