// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import type { NodeOfType, NodeType, WheelNode } from "@/lib/schema";

type ConfigFor<T extends NodeType> = NodeOfType<T>["config"];

/**
 * The config a node is born with, per §3.
 *
 * The engine requires `config` on POST /v1/nodes — it does not invent one — so whoever places a
 * node has to supply it. This lives here rather than inline at the call site because the mock
 * needs exactly the same answer: when the two disagree, the board works against the mock and
 * 422s against the engine, which is precisely the bug this file was written to close.
 *
 * Typed per node type off the node union, so adding a tenth type fails to compile here rather
 * than shipping a node the engine will reject.
 */
const DEFAULTS: { [T in NodeType]: () => ConfigFor<T> } = {
  agent: () => ({
    harness: "claude",
    system_prompt: "",
    run_on_startup: false,
    ephemeral_context: false,
  }),
  ctx: () => ({ markdown: "" }),
  table: () => ({ columns: [{ name: "value", type: "text" }] }),
  endpoint: () => ({ method: "POST", path: "/hook", response_mode: "ack" }),
  script: () => ({ language: "python", source: "print('hello from wheel')\n", timeout_secs: 60 }),
  mcp: () => ({ transport: "stdio", command: "" }),
  vault: () => ({ keys: [] }),
  chest: () => ({}),
  // A tool is born empty and manual: no document imported yet, no operations, so nothing is
  // exposed to an agent until the person imports a spec and decides who fills what.
  tool: () => ({
    kind: "http",
    base_url: "",
    operations: [],
    source: { format: "manual", imported_at: new Date().toISOString(), raw: "" },
  }),
  // Never actually called: "extension" is deliberately absent from node-meta.ts's PALETTE_ORDER,
  // so nothing in the UI should ever ask this map for one. Present only because DEFAULTS is a
  // total map over NodeType — throwing rather than inventing a fake {extension, kind, version}
  // means a future caller that DOES reach this finds out immediately, the same "fail loudly
  // rather than ship something the engine will reject" rule the rest of this file already follows.
  extension: () => {
    throw new Error("extension nodes are placed by a registered kind, never by the palette");
  },
};

export function defaultConfigFor<T extends NodeType>(type: T): ConfigFor<T> {
  return DEFAULTS[type]();
}

/** A node's config is only meaningful alongside its type; this keeps the pair together. */
export function newNodeInput<T extends NodeType>(
  type: T,
  name: string,
  position: WheelNode["position"],
) {
  return { name, type, position, config: defaultConfigFor(type) };
}
