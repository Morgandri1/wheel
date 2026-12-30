"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { useMemo } from "react";
import { PER_PROJECT_SCOPE, SCRIPT_MASKING_NOTE, envFromVaults } from "@/lib/vault-wire";
import type { WheelNode } from "@/lib/schema";

/**
 * Every environment variable an agent or script gets from its vault wires, with the vault, key and
 * mode it comes from (task 31). Names only — values never reach the UI.
 */
export function VaultEnv({ node, nodes }: { node: WheelNode; nodes: readonly WheelNode[] }) {
  const rows = useMemo(() => envFromVaults(node, nodes), [node, nodes]);
  if (!rows.length) return null;
  return (
    <div className="flex flex-col gap-1.5" data-testid="vault-env">
      <p className="text-micro font-medium text-ink-dim">Environment from vaults</p>
      <ul className="flex flex-col gap-0.5">
        {rows.map((r) => (
          <li
            key={`${r.vault}/${r.key}/${r.env}`}
            data-testid={`vault-env-${r.env}`}
            className={`flex items-baseline justify-between gap-2 text-micro ${r.skipped ? "text-ink-faint" : "text-ink"}`}
          >
            <span className={`ident ${r.skipped ? "line-through" : ""}`}>{r.env}</span>
            <span className="text-ink-dim">
              <span className="ident">
                {r.vault}/{r.key}
              </span>{" "}
              · {r.mode}
              {r.skipped ? ` · skipped: ${r.skipped}` : ""}
            </span>
          </li>
        ))}
      </ul>
      <p className="text-micro text-ink-faint">{PER_PROJECT_SCOPE}</p>
      {node.type === "script" ? <p className="text-micro text-ink-faint">{SCRIPT_MASKING_NOTE}</p> : null}
    </div>
  );
}
