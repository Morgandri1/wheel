// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

/**
 * The §3 wire semantics matrix, as data.
 *
 * Default DENY: anything not enumerated here is rejected. The engine and the API
 * enforce this independently — this copy exists so the UI can offer only legal
 * wire types instead of letting people discover the rules through error toasts.
 * When the engine disagrees with us, the engine is right and we surface its
 * rejection verbatim (see `components/board/WireTypePopover`).
 *
 * Source of truth: docs/ARCHITECTURE.md §3. Keep in lockstep.
 */
import type { NodeKindSpec, NodeType, WireType } from "@/lib/schema";

export interface WireRule {
  from: NodeType;
  to: NodeType;
  type: WireType;
  /** Short imperative for the wire-type popover. */
  label: string;
  /**
   * Plain language from the source's point of view — `wheel connections` style.
   * `grants` is the same sentence; the popover and the inspector read it under that
   * name because there it answers "what does picking this give me?".
   */
  outgoing: string;
  /** Plain language from the target's point of view. */
  incoming: string;
  /** The `wheel` commands this wire unlocks, verbatim from §3. */
  commands: string[];
  /** §3: `write` implies `read` on table and chest. */
  implies?: WireType[];
  /** ctx → agent is prepended to the prompt, not delivered as a turn. Drawn differently. */
  injection?: boolean;
}

export const WIRE_MATRIX: readonly WireRule[] = [
  // ── agent ─────────────────────────────────────────────────────────────────
  {
    from: "agent",
    to: "agent",
    type: "send",
    label: "Send messages",
    outgoing: "you can prompt it",
    incoming: "it can prompt you",
    commands: ['wheel msg <agent> "..."'],
  },
  {
    from: "agent",
    to: "ctx",
    type: "read",
    label: "Read markdown",
    outgoing: "you can read its markdown",
    incoming: "it can read your markdown",
    commands: ["wheel read <ctx>"],
  },
  {
    from: "agent",
    to: "ctx",
    type: "write",
    label: "Replace markdown",
    outgoing: "you can replace its markdown",
    incoming: "it can replace your markdown",
    commands: ['wheel write <ctx> "..."', "wheel write <ctx> --file f.md"],
    implies: ["read"],
  },
  {
    from: "agent",
    to: "table",
    type: "read",
    label: "Read rows",
    outgoing: "you can read its rows",
    incoming: "it can read your rows",
    commands: ["wheel read <table>/<row>", "wheel ls <table>", 'wheel query <table> "SELECT ..."'],
  },
  {
    from: "agent",
    to: "table",
    type: "write",
    label: "Write rows",
    outgoing: "you can write its rows",
    incoming: "it can write your rows",
    commands: ["wheel write <table>/<row> '<json>'", "wheel rm <table>/<row>"],
    implies: ["read"],
  },
  {
    from: "agent",
    to: "vault",
    type: "read",
    label: "Read secrets",
    outgoing: "you can read its secrets",
    incoming: "it can read your secrets",
    commands: ["wheel secret get <vault>/<key>", "(also exported as env vars at spawn)"],
  },
  {
    from: "agent",
    to: "chest",
    type: "read",
    label: "Read files",
    outgoing: "you can read its files",
    incoming: "it can read your files",
    commands: ["wheel read <chest>/<path>", "wheel ls <chest> [prefix]"],
  },
  {
    from: "agent",
    to: "chest",
    type: "write",
    label: "Write files",
    outgoing: "you can write its files",
    incoming: "it can write your files",
    commands: ["wheel write <chest>/<path> --file f", "wheel rm <chest>/<path>"],
    implies: ["read"],
  },
  {
    from: "agent",
    to: "script",
    type: "read",
    label: "Run as a tool",
    outgoing: "you can run it",
    incoming: "it can run you",
    commands: ["wheel run <script> [args...]"],
  },
  {
    from: "agent",
    to: "mcp",
    type: "read",
    label: "Attach tools",
    outgoing: "its tools are attached to you at next start",
    incoming: "your tools are attached to it at its next start",
    commands: ["(attached to the harness config — no CLI call)"],
  },
  {
    from: "agent",
    to: "tool",
    type: "read",
    label: "Call its operations",
    outgoing: "you can call its operations",
    incoming: "it can call your operations",
    commands: [
      "wheel tool ls <tool>",
      "wheel tool call <tool> <op> '<json args>'",
      "(each enabled op is also an MCP tool `<tool>__<op>`)",
    ],
  },

  // ── ctx ───────────────────────────────────────────────────────────────────
  {
    from: "ctx",
    to: "agent",
    type: "send",
    label: "Inject into prompt",
    outgoing: "your markdown is injected into its prompt",
    incoming: "its markdown is injected into your prompt",
    commands: ["(prepended as `# Context: <name>` on start and after every context clear)"],
    injection: true,
  },

  // ── endpoint ──────────────────────────────────────────────────────────────
  {
    from: "endpoint",
    to: "agent",
    type: "send",
    label: "Deliver hits as messages",
    outgoing: "your HTTP hits are delivered to it as messages",
    incoming: "its HTTP hits arrive as messages",
    commands: ["(each hit arrives as `<AgentPrompt from=\"<endpoint>\" type=\"endpoint\">`)"],
  },
  {
    from: "endpoint",
    to: "table",
    type: "write",
    label: "Insert body as a row",
    outgoing: "your JSON body is inserted as a row",
    incoming: "its JSON body is inserted as a row",
    commands: ["(engine inserts the request body — no CLI call)"],
  },
  {
    from: "endpoint",
    to: "script",
    type: "send",
    label: "Invoke with the request",
    outgoing: "your requests invoke it",
    incoming: "its requests invoke you",
    commands: ['(with response_mode "script", the script\'s stdout is the HTTP response body)'],
  },

  {
    from: "endpoint",
    to: "vault",
    type: "read",
    label: "Resolve its bearer secret",
    outgoing: "your bearer auth resolves from it on every hit",
    incoming: "its bearer auth resolves from you on every hit",
    commands: ['(auth.vault_ref; a mismatch answers 401 with no body)'],
  },

  // ── script ────────────────────────────────────────────────────────────────
  {
    from: "script",
    to: "agent",
    type: "send",
    label: "Send messages",
    outgoing: "you can prompt it",
    incoming: "it can prompt you",
    commands: ['wheel msg <agent> "..."'],
  },
  {
    from: "script",
    to: "ctx",
    type: "read",
    label: "Read markdown",
    outgoing: "you can read its markdown",
    incoming: "it can read your markdown",
    commands: ["wheel read <ctx>"],
  },
  {
    from: "script",
    to: "ctx",
    type: "write",
    label: "Replace markdown",
    outgoing: "you can replace its markdown",
    incoming: "it can replace your markdown",
    commands: ['wheel write <ctx> "..."'],
    implies: ["read"],
  },
  {
    from: "script",
    to: "table",
    type: "read",
    label: "Read rows",
    outgoing: "you can read its rows",
    incoming: "it can read your rows",
    commands: ["wheel read <table>/<row>", "wheel ls <table>", 'wheel query <table> "SELECT ..."'],
  },
  {
    from: "script",
    to: "table",
    type: "write",
    label: "Write rows",
    outgoing: "you can write its rows",
    incoming: "it can write your rows",
    commands: ["wheel write <table>/<row> '<json>'", "wheel rm <table>/<row>"],
    implies: ["read"],
  },
  {
    from: "script",
    to: "chest",
    type: "read",
    label: "Read files",
    outgoing: "you can read its files",
    incoming: "it can read your files",
    commands: ["wheel read <chest>/<path>", "wheel ls <chest> [prefix]"],
  },
  {
    from: "script",
    to: "chest",
    type: "write",
    label: "Write files",
    outgoing: "you can write its files",
    incoming: "it can write your files",
    commands: ["wheel write <chest>/<path> --file f", "wheel rm <chest>/<path>"],
    implies: ["read"],
  },
  {
    from: "script",
    to: "vault",
    type: "read",
    label: "Read secrets",
    outgoing: "you can read its secrets",
    incoming: "it can read your secrets",
    commands: ["wheel secret get <vault>/<key>"],
  },
  {
    from: "script",
    to: "tool",
    type: "read",
    label: "Call its operations",
    outgoing: "you can call its operations",
    incoming: "it can call your operations",
    commands: ["wheel tool ls <tool>", "wheel tool call <tool> <op> '<json args>'"],
  },

  // ── mcp ───────────────────────────────────────────────────────────────────
  // Task 31: always inject mode — only the selected keys, as the MCP server's environment.
  {
    from: "mcp",
    to: "vault",
    type: "read",
    label: "Inject selected secrets",
    outgoing: "the keys you select reach your server's environment once MCP servers are attached",
    incoming: "its selected keys reach its server's environment once MCP servers are attached",
    commands: ["(inject mode only; set in the wire inspector)"],
  },

  // ── tool ──────────────────────────────────────────────────────────────────
  {
    from: "tool",
    to: "vault",
    type: "read",
    label: "Resolve vault fills",
    outgoing: "your vault-mode fills resolve from it at call time",
    incoming: "its vault-mode fills resolve from you at call time",
    commands: ['(fills with {mode:"vault"}; values never reach the agent or /v1/board)'],
  },

  // ── extension ─────────────────────────────────────────────────────────────
  // The only cell in or out of an extension node (wheel-board's wire.rs). Only a USER creates,
  // configures or wires an extension node, and only once its kind is registered; no node token
  // can (docs/proposals/extension-nodes.md §4). In step 1 no kind is registered, so the engine
  // refuses every such wire — `canConnect` below refuses it at the drag for the same reason, by
  // checking the source node's kind against `EngineInfo.node_kinds`.
  {
    from: "extension",
    to: "agent",
    type: "send",
    label: "Send messages",
    outgoing: "you can prompt it",
    incoming: "an extension node can prompt you",
    commands: ["(delivered the same way any send wire is — no CLI surface of its own)"],
  },
] as const;

/**
 * `grants` is `outgoing` under the name the popover wants. Derived rather than
 * typed twice, so the two can never drift.
 */
export const WIRE_RULES: readonly (WireRule & { grants: string })[] = WIRE_MATRIX.map((rule) => ({
  ...rule,
  grants: rule.outgoing,
}));

const key = (from: NodeType, to: NodeType, type: WireType) => `${from}>${to}:${type}`;

const RULES_BY_KEY = new Map<string, WireRule & { grants: string }>(
  WIRE_RULES.map((rule) => [key(rule.from, rule.to, rule.type), rule]),
);

/** Every wire type legal from `from` to `to`, in read/write/send order. */
export function allowedWireTypes(from: NodeType, to: NodeType): WireType[] {
  return WIRE_MATRIX.filter((r) => r.from === from && r.to === to).map((r) => r.type);
}

export function allowedWireRules(
  from: NodeType,
  to: NodeType,
): (WireRule & { grants: string })[] {
  return WIRE_RULES.filter((r) => r.from === from && r.to === to);
}

export function isWireAllowed(from: NodeType, to: NodeType, type: WireType): boolean {
  return RULES_BY_KEY.has(key(from, to, type));
}

export function wireRule(
  from: NodeType,
  to: NodeType,
  type: WireType,
): (WireRule & { grants: string }) | undefined {
  return RULES_BY_KEY.get(key(from, to, type));
}

/** The kinds a running engine says it can run (`EngineInfo.node_kinds`), as far as wiring cares. */
export type RegisteredKinds = readonly Pick<NodeKindSpec, "extension" | "kind" | "wires">[];

/**
 * The source end of a wire. A bare type is enough for every node type but one: whether an
 * extension node may wire depends on its kind, which lives in its config.
 */
export type WireSource = NodeType | { type: NodeType; config?: unknown };

const sourceType = (s: WireSource): NodeType => (typeof s === "string" ? s : s.type);

function extensionKind(s: WireSource): { extension: string; kind: string } | null {
  if (typeof s === "string") return null;
  const c = s.config as { extension?: unknown; kind?: unknown } | undefined;
  return typeof c?.extension === "string" && typeof c.kind === "string"
    ? { extension: c.extension, kind: c.kind }
    : null;
}

/**
 * The kernel refuses any wire from an extension node whose kind the engine has not registered
 * (`UnregisteredKind`) — in step 1, every one of them. Mirroring that here keeps the board from
 * offering a wire that can only come back as a 400. Fails closed: a bare `"extension"` type, a
 * config with no kind, or engine info that hasn't loaded all read as unregistered.
 */
export function sourceMayWire(source: WireSource, kinds: RegisteredKinds = []): boolean {
  if (sourceType(source) !== "extension") return true;
  return registeredKind(source, kinds) !== null;
}

function registeredKind(source: WireSource, kinds: RegisteredKinds) {
  const k = extensionKind(source);
  if (!k) return null;
  return kinds.find((r) => r.extension === k.extension && r.kind === k.kind) ?? null;
}

/**
 * The wire types legal from this source to `to`. For every node type that is the matrix's
 * answer. An extension node is narrower: its kind must be registered, and the engine refuses any
 * cell the kind doesn't declare in `NodeKindSpec.wires` (docs/proposals/extension-nodes.md §4),
 * so only matrix cells the kind lists survive.
 */
export function wireTypesFrom(
  from: WireSource,
  to: NodeType,
  kinds: RegisteredKinds = [],
): WireType[] {
  const types = allowedWireTypes(sourceType(from), to);
  if (sourceType(from) !== "extension") return types;
  const declared = registeredKind(from, kinds)?.wires ?? [];
  return types.filter((t) => declared.some((w) => w.to === to && w.type === t));
}

/** True if any wire at all may leave `from` for `to` — used to refuse a drag before it lands. */
export function canConnect(from: WireSource, to: NodeType, kinds: RegisteredKinds = []): boolean {
  return wireTypesFrom(from, to, kinds).length > 0;
}

/** True if this source may originate any wire — ctx/table/vault/chest/mcp mostly cannot. */
export function hasOutgoingWires(from: WireSource, kinds: RegisteredKinds = []): boolean {
  return WIRE_MATRIX.some(
    (r) => r.from === sourceType(from) && wireTypesFrom(from, r.to, kinds).includes(r.type),
  );
}

/**
 * Why a source node may not wire at all, or null if it may. Separate from `explainDenial`, which
 * is about the pair: this refusal holds whatever the drag lands on.
 */
export function explainSourceRefusal(
  source: { name: string; type: NodeType; config?: unknown },
  kinds: RegisteredKinds = [],
): string | null {
  if (sourceMayWire(source, kinds)) return null;
  const k = extensionKind(source);
  const which = k ? ` (${k.extension}/${k.kind})` : "";
  return `${source.name} is an extension node whose kind${which} this engine has not registered, so it can't be wired yet.`;
}

/**
 * Why a drag from `from` to `to` is refused, or null if it may proceed to the wire-type choice.
 * The canvas opens that choice — and so offers any wire type at all — only when this is null.
 */
export function connectionRefusal(
  from: { name: string; type: NodeType; config?: unknown },
  to: { name: string; type: NodeType },
  kinds: RegisteredKinds = [],
): string | null {
  const sourceRefusal = explainSourceRefusal(from, kinds);
  if (sourceRefusal) return sourceRefusal;
  if (canConnect(from, to.type, kinds)) return null;
  // The matrix allows the pair but the kind doesn't declare it: say that, rather than
  // explainDenial's "supports send", which would read as if the drag should have worked.
  const k = extensionKind(from);
  if (k && allowedWireTypes(from.type, to.type).length > 0) {
    return `${from.name}'s kind (${k.extension}/${k.kind}) doesn't declare a wire to a ${to.type}, so it can't wire ${to.name}.`;
  }
  return explainDenial(from.name, from.type, to.name, to.type);
}

export function hasIncomingWires(to: NodeType): boolean {
  return WIRE_MATRIX.some((r) => r.to === to);
}

/** Node types `from` may legally wire to. Drives the palette's "what next" hints. */
export function connectableTargets(from: NodeType): NodeType[] {
  return [...new Set(WIRE_MATRIX.filter((r) => r.from === from).map((r) => r.to))];
}

/**
 * Why a wire was refused, in the engine's own voice (§3: exit code 3 wording).
 * Shown before we ever hit the network, so the refusal is instant.
 */
export function explainDenial(
  fromName: string,
  fromType: NodeType,
  toName: string,
  toType: NodeType,
  /** Omitted while dragging, before a wire type has been chosen. */
  type?: WireType,
): string {
  const legal = allowedWireTypes(fromType, toType);
  if (legal.length === 0) {
    return `No wire can go from ${fromType} to ${toType}. ${fromName} cannot reach ${toName}.`;
  }
  if (!type) return `${fromName} → ${toName} supports ${legal.join(", ")}.`;
  return `A ${fromType} cannot ${type} a ${toType}. Legal here: ${legal.join(", ")}.`;
}

/** ctx → agent (send) is prepended to the prompt rather than delivered — drawn as an injection. */
export function isInjection(from: NodeType, to: NodeType, type: WireType): boolean {
  return wireRule(from, to, type)?.injection === true;
}

/**
 * §3: on ctx, table and chest a `write` wire carries `read` with it, so the popover
 * can say that choosing write is not the narrower grant it looks like.
 */
export function impliesRead(from: NodeType, to: NodeType): boolean {
  return wireRule(from, to, "write")?.implies?.includes("read") ?? false;
}
