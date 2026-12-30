"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { useEffect, useMemo, useState } from "react";
import { Button } from "@/components/ui";
import { toast } from "@/components/ui/toast";
import { ApiError } from "@/lib/auth";
import { tierAtLeast } from "@/lib/tiers";
import {
  INFERENCE_KEYS,
  MCP_INJECT_NOTE,
  NOT_FOR_AGENT_HINT,
  TO_READ_CONSEQUENCE,
  envNameProblem,
  initialInject,
  isReservedEnvName,
  modeWording,
  takesEnvNames,
  vaultWireSource,
  type VaultWireSource,
} from "@/lib/vault-wire";
import type { InjectKey, WheelNode, Wire } from "@/lib/schema";
import { EnvPending, stopTurnAndReport } from "@/components/inspector/env-pending";
import type { EngineApi } from "@/lib/api";

/**
 * One picked wire: what it is and, for a vault wire, its mode (task 31): `read` gives every value,
 * `inject` only the selected keys. Changing it is offered to Admins; the engine decides.
 */
export function WireInspector({
  from,
  to,
  wire,
  tier,
  onSetInject,
  onWireGone,
  api,
  onAgentStopped,
}: {
  from: WheelNode;
  to: WheelNode;
  wire: Wire;
  /** The caller's tier; decides what is offered, never what is allowed. */
  tier?: string;
  /** PATCH the wire's mode: a key list is inject, `null` is read. */
  onSetInject: (inject: InjectKey[] | null) => Promise<void>;
  /** The engine no longer has this wire; the caller refreshes the board and closes this. */
  onWireGone: () => void;
  /** Where Stop now sends the wire's agent its interrupt, so a pending env change applies at once. */
  api: Pick<EngineApi, "agent">;
  /** Stop now ran; the caller refreshes the board. */
  onAgentStopped: () => void;
}) {
  const source = vaultWireSource(from.type, to.type, wire.type);
  return (
    <div className="plate flex w-[360px] flex-col gap-2 p-3" data-testid="wire-inspector">
      <p className="text-meta">
        <span className="ident">{from.name}</span> → <span className="ident">{to.name}</span>{" "}
        <span className="text-ink-dim">· {wire.type}</span>
      </p>
      {source && to.type === "vault" ? (
        <VaultWireMode
          source={source}
          from={from}
          vault={to}
          vaultKeys={to.config.keys}
          inject={wire.inject ?? null}
          admin={tierAtLeast(tier, "admin")}
          onSetInject={onSetInject}
          onWireGone={onWireGone}
        />
      ) : null}
      {source ? (
        <EnvPending node={from} onStop={() => void stopTurnAndReport(api, from, onAgentStopped)} testId="wire-env-pending" stopTestId="btn-wire-env-pending-stop" />
      ) : null}
    </div>
  );
}

function VaultWireMode({
  source,
  from,
  vault,
  vaultKeys,
  inject,
  admin,
  onSetInject,
  onWireGone,
}: {
  source: VaultWireSource;
  from: WheelNode;
  vault: WheelNode;
  vaultKeys: readonly string[];
  inject: InjectKey[] | null;
  admin: boolean;
  onSetInject: (inject: InjectKey[] | null) => Promise<void>;
  onWireGone: () => void;
}) {
  const mode = inject ? "inject" : "read";
  const [confirmingRead, setConfirmingRead] = useState(false);
  const [busy, setBusy] = useState(false);
  const [refusal, setRefusal] = useState<string | null>(null);

  /** The engine's own words for a refusal stay on screen; a vanished wire hands back to the board. */
  const save = async (next: InjectKey[] | null) => {
    setBusy(true);
    setRefusal(null);
    try {
      await onSetInject(next);
      setConfirmingRead(false);
    } catch (e) {
      if (e instanceof ApiError && (e.code === "wire_not_found" || e.code === "wire_exists")) {
        toast("This wire was removed.");
        onWireGone();
        return;
      }
      setRefusal((e as Error).message || "The engine refused that change.");
    } finally {
      setBusy(false);
    }
  };

  const toInject = () => void save(initialInject(source, from, vault));
  const readWidens = source !== "tool";

  return (
    <div className="flex flex-col gap-2">
      {source === "mcp" ? (
        <p className="text-micro text-ink-dim" data-testid="wire-mode-mcp">
          Inject only. {MCP_INJECT_NOTE}
        </p>
      ) : (
        <div className="flex gap-1" role="group" aria-label="Vault wire mode">
          <Button
            size="sm"
            tone={mode === "read" ? "primary" : "default"}
            aria-pressed={mode === "read"}
            data-testid="wire-mode-read"
            disabled={!admin || busy || mode === "read"}
            onClick={() => (readWidens ? setConfirmingRead(true) : void save(null))}
          >
            Read
          </Button>
          <Button
            size="sm"
            tone={mode === "inject" ? "primary" : "default"}
            aria-pressed={mode === "inject"}
            data-testid="wire-mode-inject"
            disabled={!admin || busy || mode === "inject"}
            onClick={toInject}
          >
            Inject
          </Button>
        </div>
      )}

      <p className="text-micro text-ink-dim" data-testid="wire-mode-wording">
        {modeWording(mode, source)}
      </p>

      {confirmingRead ? (
        <div role="alertdialog" aria-label="Switch to read" data-testid="confirm-wire-read" className="flex flex-col gap-2">
          <p className="text-micro text-[var(--danger)]">{TO_READ_CONSEQUENCE}</p>
          <div className="flex justify-end gap-2">
            <Button size="sm" tone="ghost" disabled={busy} onClick={() => setConfirmingRead(false)}>
              Cancel
            </Button>
            <Button size="sm" tone="danger" data-testid="btn-confirm-wire-read" disabled={busy} onClick={() => void save(null)}>
              Switch to Read
            </Button>
          </div>
        </div>
      ) : null}

      {mode === "read" && takesEnvNames(source) ? <ReservedSkipped keys={vaultKeys} /> : null}

      {inject ? (
        <KeyPicker
          source={source}
          vaultKeys={vaultKeys}
          inject={inject}
          editable={admin && !busy}
          onSave={(next) => void save(next)}
        />
      ) : null}

      {refusal ? (
        <p className="text-micro text-[var(--danger)]" role="alert" data-testid="wire-mode-refusal">
          {refusal}
        </p>
      ) : null}

      {admin ? null : (
        <p className="text-micro text-ink-faint">Only an Admin can change how this vault is wired.</p>
      )}
    </div>
  );
}

function ReservedSkipped({ keys }: { keys: readonly string[] }) {
  const reserved = keys.filter(isReservedEnvName);
  if (!reserved.length) return null;
  return (
    <p className="text-micro text-ink-faint" data-testid="wire-reserved-skipped">
      Would be skipped at spawn: reserved name <span className="ident">{reserved.join(", ")}</span>
    </p>
  );
}

interface Row {
  key: string;
  selected: boolean;
  env: string;
  inVault: boolean;
}

function rowsOf(vaultKeys: readonly string[], inject: InjectKey[]): Row[] {
  const picked = new Map(inject.map((p) => [p.key, p.env ?? ""]));
  const keys = [...vaultKeys, ...inject.map((p) => p.key).filter((k) => !vaultKeys.includes(k))];
  return keys.map((key) => ({ key, selected: picked.has(key), env: picked.get(key) ?? "", inVault: vaultKeys.includes(key) }));
}

/** A key list as a comparable string: order-free, and an empty env is the same as none. */
function selectionOf(list: InjectKey[]): string {
  return list
    .map((p) => `${p.key}=${p.env ?? ""}`)
    .sort()
    .join("\n");
}

function KeyPicker({
  source,
  vaultKeys,
  inject,
  editable,
  onSave,
}: {
  source: VaultWireSource;
  vaultKeys: readonly string[];
  inject: InjectKey[];
  editable: boolean;
  onSave: (inject: InjectKey[]) => void;
}) {
  const saved = useMemo(() => rowsOf(vaultKeys, inject), [vaultKeys, inject]);
  const [rows, setRows] = useState(saved);
  useEffect(() => setRows(saved), [saved]);

  const envs = takesEnvNames(source);
  const draft: InjectKey[] = rows
    .filter((r) => r.selected)
    .map((r) => (envs && r.env.trim() ? { key: r.key, env: r.env.trim() } : { key: r.key }));
  const problems = rows.map((r) => (r.selected && envs ? envNameProblem(r.env.trim() || r.key) : null));
  const dirty = selectionOf(draft) !== selectionOf(inject);

  const edit = (i: number, patch: Partial<Row>) => setRows((prev) => prev.map((r, j) => (j === i ? { ...r, ...patch } : r)));

  if (!rows.length) {
    return <p className="text-micro text-ink-faint">This vault has no keys yet.</p>;
  }

  return (
    <div className="flex flex-col gap-1.5" data-testid="inject-key-picker">
      {rows.map((r, i) => (
        <div key={r.key} className="flex flex-col gap-0.5">
          <div className="flex items-center gap-2">
            <label className="flex min-w-0 flex-1 items-center gap-1.5 text-micro">
              <input
                type="checkbox"
                data-testid={`inject-key-${r.key}`}
                checked={r.selected}
                disabled={!editable}
                onChange={(e) => edit(i, { selected: e.target.checked })}
              />
              <span className="ident truncate">{r.key}</span>
            </label>
            {envs && r.selected ? (
              <input
                aria-label={`Env var name for ${r.key}`}
                data-testid={`inject-env-${r.key}`}
                className="ident w-[150px] rounded-control border border-rule bg-[var(--panel-0)] px-1.5 py-0.5 text-micro"
                placeholder={r.key}
                value={r.env}
                disabled={!editable}
                onChange={(e) => edit(i, { env: e.target.value })}
              />
            ) : null}
          </div>
          {r.inVault ? null : <span className="text-micro text-[var(--danger)]">Would be skipped at spawn: not in the vault</span>}
          {problems[i] ? <span className="text-micro text-[var(--danger)]">{problems[i]}</span> : null}
          {source === "agent" && !INFERENCE_KEYS.includes(r.key) ? (
            <span className="text-micro text-ink-faint">{NOT_FOR_AGENT_HINT}</span>
          ) : null}
        </div>
      ))}
      {editable ? (
        <div className="flex justify-end">
          <Button
            size="sm"
            tone="primary"
            data-testid="btn-inject-save"
            disabled={!dirty || problems.some(Boolean)}
            onClick={() => onSave(draft)}
          >
            Save keys
          </Button>
        </div>
      ) : null}
    </div>
  );
}
