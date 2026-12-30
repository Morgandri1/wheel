// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { RESERVED_ENV_RULES, type InjectKey, type NodeType, type SkippedEnv, type WheelNode, type Wire, type WireType } from "@/lib/schema";

/**
 * Task 31: a `read` wire to a vault from an agent, script, tool or MCP server has a mode.
 * `read` (inject absent) gives every value; `inject` gives only the selected keys, as environment
 * variables (for a tool: only the keys its fills may name). An MCP wire is always `inject`.
 */
export type VaultWireSource = "agent" | "script" | "tool" | "mcp";

export function vaultWireSource(fromType: NodeType, toType: NodeType, wireType: WireType): VaultWireSource | null {
  if (toType !== "vault" || wireType !== "read") return null;
  return fromType === "agent" || fromType === "script" || fromType === "tool" || fromType === "mcp" ? fromType : null;
}

export const isInjectMode = (wire: Wire): boolean => Array.isArray(wire.inject);

/** Only agents and scripts get environment variables; a tool's selection only limits its fills. */
export const takesEnvNames = (source: VaultWireSource): boolean => source === "agent" || source === "script";

/** The plan's wording for each mode, for the kind of node the wire comes from. */
export function modeWording(mode: "read" | "inject", source: VaultWireSource): string {
  if (source === "tool") {
    return mode === "read"
      ? "This tool's vault fills may name any key in this vault."
      : "This tool's vault fills may name only the selected keys.";
  }
  const noun = source === "mcp" ? "MCP server" : source;
  return mode === "read"
    ? `This ${noun} can read every value in this vault (wheel secret get), and all of them are in its environment.`
    : `Only the selected values are put in this ${noun}'s environment. It cannot fetch others. Anything in its environment can be read by the ${noun} and its AI provider.`;
}

export const TO_READ_CONSEQUENCE = "Every key in this vault becomes readable by the agent and its AI provider.";
export const MCP_INJECT_NOTE = "Used once MCP servers are attached.";
export const NOT_FOR_AGENT_HINT = "Give this secret to a tool or script instead.";
export const PER_PROJECT_SCOPE =
  "Each injected value is shared per project: other agents, scripts and MCP servers on this board can read it until per-node isolation lands.";
export const SCRIPT_MASKING_NOTE = "Values are masked from callers that can't read them.";

/** The credentials a harness signs in with; an agent wire pre-selects whichever the vault holds. */
export const INFERENCE_KEYS: readonly string[] = [
  "CLAUDE_CODE_OAUTH_TOKEN",
  "ANTHROPIC_API_KEY",
  "CODEX_API_KEY",
  "CODEX_AUTH_JSON",
];

const ENV_NAME = /^[A-Z_][A-Z0-9_]*$/;
/**
 * Why an env name would be refused, or null. A courtesy that mirrors plan §2.2 so the problem
 * shows while typing; the engine's own refusal is the authority and is shown as it comes.
 */
export function envNameProblem(name: string): string | null {
  if (!ENV_NAME.test(name)) return "Use capital letters, digits and _, not starting with a digit.";
  const reason = reservedReason(name);
  return reason ? `${name} is reserved: ${reason}.` : null;
}

export function isReservedEnvName(name: string): boolean {
  return reservedReason(name) !== null;
}

function reservedReason(name: string): string | null {
  const upper = name.toUpperCase();
  const rule = RESERVED_ENV_RULES.find(
    (r) =>
      r.names.includes(name) ||
      r.prefixes.some((p) => name.startsWith(p)) ||
      r.suffixes_any_case.some((suffix) => upper.endsWith(suffix)),
  );
  return rule?.reason ?? null;
}

/** The keys a tool's vault fills name in this vault, so drawing the wire never invalidates the tool. */
export function toolFillKeys(tool: WheelNode, vaultName: string): string[] {
  if (tool.type !== "tool") return [];
  const keys = new Set<string>();
  for (const op of tool.config.operations ?? []) {
    for (const p of op.params ?? []) {
      const ref = p.fill?.mode === "vault" ? p.fill.vault_ref : null;
      if (ref?.startsWith(`${vaultName}/`)) keys.add(ref.slice(vaultName.length + 1));
    }
  }
  return [...keys];
}

/** What a vault wire drawn in the UI is created with (plan §5): never live in `read` unasked. */
export function initialInject(source: VaultWireSource, from: WheelNode, vault: WheelNode): InjectKey[] {
  const held = vault.type === "vault" ? vault.config.keys : [];
  switch (source) {
    case "agent":
      return INFERENCE_KEYS.filter((k) => held.includes(k)).map((key) => ({ key }));
    case "tool":
      return toolFillKeys(from, vault.name).map((key) => ({ key }));
    case "script":
    case "mcp":
      return [];
  }
}

export const UNRESOLVED_WIRE_END = "One end of that wire is no longer on the board. Nothing was created.";

/**
 * The `inject` a wire drawn from `fromId` to `toId` is created with; undefined for a non-vault
 * wire. An end that can't be resolved refuses the draw: falling back to a create without inject
 * would make a vault wire `read`.
 */
export function drawnWireInject(
  byId: ReadonlyMap<string, WheelNode>,
  fromId: string,
  toId: string,
  type: WireType,
): InjectKey[] | undefined {
  const from = byId.get(fromId);
  const to = byId.get(toId);
  if (!from || !to) throw new Error(UNRESOLVED_WIRE_END);
  const source = vaultWireSource(from.type, to.type, type);
  return source ? initialInject(source, from, to) : undefined;
}

export interface EnvRow {
  env: string;
  vault: string;
  key: string;
  mode: "read" | "inject";
  /** What the engine skipped at the last spawn, from `state.skipped_env`; null when it wasn't. */
  skipped: "not in the vault" | "reserved name" | null;
}

/** The engine's report of what it skipped at the last spawn; empty before one, and for non-agents. */
export function skippedEnv(node: WheelNode): SkippedEnv[] {
  const reported = node.state?.skipped_env;
  return Array.isArray(reported) ? reported : [];
}

const SKIPPED_WORDING = { reserved: "reserved name", missing: "not in the vault" } as const;

/** Each environment variable an agent or script gets from its vault wires, derived from the board. */
export function envFromVaults(node: WheelNode, nodes: readonly WheelNode[]): EnvRow[] {
  const skipped = skippedEnv(node);
  const skipOf = (vault: string, key: string) => {
    const hit = skipped.find((s) => s.vault === vault && s.key === key);
    return hit ? SKIPPED_WORDING[hit.reason] : null;
  };
  const rows: EnvRow[] = [];
  for (const wire of node.wires ?? []) {
    const vault = nodes.find((n) => n.id === wire.to);
    if (vault?.type !== "vault" || vaultWireSource(node.type, vault.type, wire.type) === null) continue;
    if (Array.isArray(wire.inject)) {
      for (const pick of wire.inject) {
        rows.push({ env: pick.env || pick.key, vault: vault.name, key: pick.key, mode: "inject", skipped: skipOf(vault.name, pick.key) });
      }
    } else {
      for (const key of vault.config.keys) {
        rows.push({ env: key, vault: vault.name, key, mode: "read", skipped: skipOf(vault.name, key) });
      }
    }
  }
  return rows;
}

/** The mode a vault wire shows on the board. A tool's `read` wire is a plain read: no badge. */
export function vaultWireBadge(source: VaultWireSource | null, wire: Wire): string | null {
  if (!source) return null;
  if (Array.isArray(wire.inject)) return `inject ${wire.inject.length}`;
  return takesEnvNames(source) ? "read: all keys" : null;
}

export const APPLIES_AFTER_TURN = "Applies after the current turn: the agent keeps its old environment until the engine parks it.";
export const STOP_NOW_HINT = "Stop now ends the current turn and parks the agent; it resumes with the new environment.";
export const ALREADY_PARKED = "Already parked; it will use the new environment.";
export const STOPPED_PARKED = "Stopped; it resumes with the new environment.";
export const RESTARTED_NEW_ENV = "Stopped; restarted with the new environment for queued messages.";
export const NOTHING_TO_STOP = "Nothing was running to stop; it keeps the old environment until it parks.";
export const MAYBE_OLD_ENV =
  "If a turn was running it was stopped and restarts with the new environment; otherwise the agent keeps the old environment until it parks.";
export const CUT_OFF_WITH_STOP = "To cut it off now, use Stop (ends the session).";
export const NARROWS_UNKNOWN = "If a key was removed, changed or no longer wired, this agent keeps the old value until it parks.";
export const NARROWED_NOT_CONTAINMENT =
  "A key was removed, its value changed, or a wire narrowed, but this agent keeps the old values until its current turn ends, which can take hours. That is not containment: it may already have copied them.";

/**
 * The engine marks an agent whose effective vault env changed while its process is alive: a mode or
 * selection change, a grant cascade, a key rotated or deleted. The env catches up when the engine
 * parks it after the current turn. Read through here so the field's name lives in one place.
 */
export function envPending(node: WheelNode): boolean {
  return node.state?.env_pending === true;
}

/**
 * Whether the pending change takes something away (`state.env_pending_narrows`). An absent field is
 * unknown, not false, until every engine sends it: claiming "nothing was removed" would be the
 * dangerous direction.
 */
export function envPendingNarrows(node: WheelNode): "yes" | "no" | "unknown" {
  if (!envPending(node)) return "no";
  const narrows = (node.state as { env_pending_narrows?: boolean } | null | undefined)?.env_pending_narrows;
  if (narrows === true) return "yes";
  return narrows === false ? "no" : "unknown";
}
