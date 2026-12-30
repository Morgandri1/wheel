// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import type { NodeType, WireType } from "@/lib/schema";

export interface PlanWire {
  from: string;
  to: string;
  type: WireType;
}

export interface PatchDetail {
  name: string;
  /** The fields this patch writes. Everything else keeps whatever it holds now. */
  fields: string[];
  /** Fields where a WHOLE list is replaced — RFC 7386 has no element-wise array merge. */
  replaced_arrays: string[];
}

export interface DeleteNode {
  name: string;
  type: NodeType;
  /** Wires that go when the node does. A consequence, not a second decision. */
  wires: PlanWire[];
}

export type WorkspaceGitValue = string | null;

/**
 * One workspace source an apply would set or change: a repository URL, the git ref it checks out, or
 * the vault that holds its clone token. `old: null` is a source that does not exist yet (a new agent or workspace), `new: null`
 * one that goes away. The plan digest covers these, so consenting binds to these exact values.
 */
export interface WorkspaceGitChange {
  node: string;
  path: string;
  field: "url" | "ref" | "vault_ref";
  old: WorkspaceGitValue;
  new: WorkspaceGitValue;
}

export interface ApplyPlan {
  create_nodes: string[];
  patch_nodes: string[];
  create_wires: PlanWire[];
  patch_details: PatchDetail[];
  delete_wires: PlanWire[];
  delete_nodes: DeleteNode[];
  /** Absent from an older API; read as "nothing to show", never as "nothing changes". */
  workspace_git: WorkspaceGitChange[];
  /**
   * Entries the plan lists that this page can't show faithfully. Consent binds to every entry, so any
   * of these blocks Apply rather than letting the user approve something they never saw.
   */
  workspace_git_unreadable: number;
}

/** What the user is being asked to allow, ready-made by the server rather than derived here. */
export interface ApplyConsent {
  would_modify?: string[];
  would_wire?: PlanWire[];
  would_delete?: { name: string; type: NodeType; destroys: string }[];
  would_unwire?: PlanWire[];
  /** Set these and re-apply. */
  grant: ApplyGrantName[];
}

export type ApplyGrantName = "allow_patch" | "allow_wire" | "allow_delete" | "allow_unwire";

/** The four consents, as the apply call carries them. */
export type ApplyGrants = Partial<Record<ApplyGrantName, boolean>>;

export interface ApplyFailure {
  step: string;
  error: string;
  /** Present when the step was about a wire — lets the failure be drawn ON the edge. */
  wire?: PlanWire;
  /** Present when the step was about a node. */
  node?: string;
}

export interface ApplyReport {
  created_nodes: string[];
  patched_nodes: string[];
  created_wires: PlanWire[];
  deleted_nodes: string[];
  deleted_wires: PlanWire[];
  failures: ApplyFailure[];
}

export interface Refusal {
  code: string;
  message: string;
}

export type ApplyOutcome =
  | { kind: "plan"; plan: ApplyPlan; digest: string | null }
  | { kind: "applied"; report: ApplyReport }
  | { kind: "partial"; report: ApplyReport }
  | { kind: "refused"; refusals: Refusal[]; message: string; consent: ApplyConsent | null }
  /**
   * The board moved between the plan the user read and the apply they pressed, or a destructive
   * apply arrived without confirming a plan at all. Its own outcome because the answer is neither
   * "it failed" nor "try again": the user has to read the NEW plan before any of it happens.
   */
  | { kind: "stale"; plan: ApplyPlan; digest: string | null; message: string };

/**
 * Branch on `applied`, never on the status code.
 *
 * 207 is a 2xx and means the board is PARTLY realised. A client that treats 2xx as fine reports a
 * half-applied board as success — the single outcome this whole step exists to prevent — so the
 * boolean is the authority and the status is only corroboration (API's board-apply-shape.md).
 */
export function readOutcome(status: number, body: unknown): ApplyOutcome {
  const b = (body ?? {}) as {
    applied?: unknown;
    plan?: ApplyPlan;
    plan_digest?: unknown;
    code?: unknown;
    report?: ApplyReport;
    refusals?: { message?: string; refusal?: { code?: string } }[];
    consent?: ApplyConsent;
    message?: string;
  };
  const digest = typeof b.plan_digest === "string" ? b.plan_digest : null;

  if (status === 422 || Array.isArray(b.refusals)) {
    return {
      kind: "refused",
      message: typeof b.message === "string" ? b.message : "The board was refused.",
      refusals: (b.refusals ?? []).map((r) => ({
        code: r.refusal?.code ?? "refused",
        message: r.message ?? "No reason given.",
      })),
      consent: normaliseConsent(b.consent),
    };
  }

  // The plan the user read is gone: either it changed underneath, or a destructive apply arrived
  // without confirming one. Never treated as a failure to retry — the new plan has to be read.
  if (status === 409 && b.plan) {
    return {
      kind: "stale",
      plan: normalisePlan(b.plan),
      digest,
      message:
        typeof b.message === "string"
          ? b.message
          : "The board changed since this plan was shown. Nothing was applied.",
    };
  }

  if (b.plan) return { kind: "plan", plan: normalisePlan(b.plan), digest };

  const report = normaliseReport(b.report);
  // `applied` is the authority. A missing field is treated as NOT applied: claiming success from an
  // absent boolean is exactly the direction this must never fail in.
  return b.applied === true ? { kind: "applied", report } : { kind: "partial", report };
}

const normalisePlan = (p: ApplyPlan): ApplyPlan => ({
  create_nodes: p.create_nodes ?? [],
  patch_nodes: p.patch_nodes ?? [],
  create_wires: (p.create_wires ?? []).filter(isWire),
  patch_details: p.patch_details ?? [],
  delete_wires: (p.delete_wires ?? []).filter(isWire),
  delete_nodes: p.delete_nodes ?? [],
  ...normaliseWorkspaceGit(p.workspace_git),
});

const normaliseReport = (r: ApplyReport | undefined): ApplyReport => ({
  created_nodes: r?.created_nodes ?? [],
  patched_nodes: r?.patched_nodes ?? [],
  created_wires: (r?.created_wires ?? []).filter(isWire),
  deleted_nodes: r?.deleted_nodes ?? [],
  deleted_wires: (r?.deleted_wires ?? []).filter(isWire),
  failures: r?.failures ?? [],
});

/**
 * A consent prompt is only worth showing if it names something AND says which flag answers it. A
 * half-read one would render a button that grants nothing.
 */
function normaliseConsent(c: ApplyConsent | undefined): ApplyConsent | null {
  if (!c || !Array.isArray(c.grant) || c.grant.length === 0) return null;
  return {
    would_modify: c.would_modify ?? [],
    would_wire: (c.would_wire ?? []).filter(isWire),
    would_delete: c.would_delete ?? [],
    would_unwire: (c.would_unwire ?? []).filter(isWire),
    grant: c.grant,
  };
}

/**
 * Kept deliberately: API pinned the structured shape with tests, but a wire that does not match it
 * is dropped from the styled render rather than guessed at. A shape change should degrade to
 * "not drawn", never to "drawn as the wrong wire type".
 */
function isWire(w: unknown): w is PlanWire {
  const c = w as PlanWire;
  return !!c && typeof c.from === "string" && typeof c.to === "string" && typeof c.type === "string";
}

function normaliseWorkspaceGit(raw: unknown): Pick<ApplyPlan, "workspace_git" | "workspace_git_unreadable"> {
  if (raw === undefined) return { workspace_git: [], workspace_git_unreadable: 0 };
  if (!Array.isArray(raw)) return { workspace_git: [], workspace_git_unreadable: 1 };
  const workspace_git = raw.flatMap((r) => {
    const c = readWorkspaceGitChange(r);
    return c ? [c] : [];
  });
  const unshowable = workspace_git.filter((c) => hasUnparseableUrl(c) || hasNonPrintable(c)).length;
  return { workspace_git, workspace_git_unreadable: raw.length - workspace_git.length + unshowable };
}

/**
 * Any character outside printable ASCII blocks Apply. A bidi override, a zero-width space or a
 * lookalike letter can make a hostile source read as a trusted one, and an escape is easy to skim
 * past. The row is still listed, escaped, so the user can see which one it is.
 */
function hasNonPrintable(c: WorkspaceGitChange): boolean {
  return [c.node, c.path, c.old, c.new].some((v) => v !== null && /[^\x20-\x7e]/.test(v));
}

/** Shown, so the user sees which entry it is, but counted as unshowable: its host can't be named. */
function hasUnparseableUrl(c: WorkspaceGitChange): boolean {
  return c.field === "url" && [c.old, c.new].some((u) => u !== null && urlHost(u) === null);
}

function readValue(v: unknown): WorkspaceGitValue | undefined {
  return v === null || typeof v === "string" ? v : undefined;
}

function readWorkspaceGitChange(r: unknown): WorkspaceGitChange | null {
  const w = (r ?? {}) as Record<string, unknown>;
  const before = readValue(w.old);
  const after = readValue(w.new);
  if (typeof w.node !== "string" || typeof w.path !== "string") return null;
  if (w.field !== "url" && w.field !== "ref" && w.field !== "vault_ref") return null;
  if (before === undefined || after === undefined) return null;
  return { node: w.node, path: w.path, field: w.field, old: before, new: after };
}

function urlHost(url: string): string | null {
  try {
    return new URL(url).host || null;
  } catch {
    return null;
  }
}

/**
 * Every character outside printable ASCII as a visible escape. A bidi override, a zero-width space
 * or a lookalike letter can make a hostile URL read as a trusted one; escaped, it can't.
 */
export function visible(text: string): string {
  let out = "";
  for (const ch of text) {
    const code = ch.codePointAt(0)!;
    out += code >= 0x20 && code <= 0x7e ? ch : `⟨U+${code.toString(16).toUpperCase().padStart(4, "0")}⟩`;
  }
  return out;
}

const FIELD_LABEL: Record<WorkspaceGitChange["field"], string> = {
  url: "repository",
  ref: "branch/ref",
  vault_ref: "token vault",
};

/**
 * One workspace source change, old → new, so a swapped repository or token vault is read before
 * anyone consents to it. Never a generic "workspaces replaced".
 */
export function workspaceGitLine(c: WorkspaceGitChange): string {
  const where = `${visible(c.node)} ${visible(c.path)}`;
  const before = c.old === null ? null : visible(c.old);
  const after = c.new === null ? null : visible(c.new);
  if (c.old === c.new) return `${where}: ${FIELD_LABEL[c.field]} ${before ?? "none"} (unchanged)`;
  if (c.field === "url") {
    if (before === null) return `${where}: clones ${after}`;
    if (after === null) return `${where}: no longer clones ${before}`;
    return `${where}: repository ${before} → ${after}`;
  }
  if (c.field === "ref") {
    if (before === null) return `${where}: checks out branch/ref ${after}`;
    if (after === null) return `${where}: no longer pins branch/ref ${before} (default branch)`;
    return `${where}: branch/ref ${before} → ${after}`;
  }
  if (before === null) return `${where}: clone token from vault ${after}`;
  if (after === null) return `${where}: no clone token (was vault ${before})`;
  return `${where}: token vault changed: ${before} → ${after}`;
}

/** The host a url entry points at, said on its own and before the URL, so it can't hide inside one. */
export function workspaceGitHost(c: WorkspaceGitChange): string | null {
  if (c.field !== "url") return null;
  const hosts = [c.old, c.new].flatMap((u) => {
    if (u === null) return [];
    const host = urlHost(u);
    return [host === null ? "unparseable URL" : visible(host)];
  });
  const [first, second] = hosts;
  if (second === undefined || first === second) return `repository host: ${first}`;
  return `repository host: ${first} → ${second}`;
}

/** Apply stays disabled while the plan holds workspace changes this page can't show. */
export function planHasUnshowable(plan: ApplyPlan): boolean {
  return plan.workspace_git_unreadable > 0;
}

/** What the plan will change, in one sentence, for the confirm button's own label. */
export function planSummary(plan: ApplyPlan): string {
  const parts: string[] = [];
  if (plan.create_nodes.length) parts.push(`create ${plan.create_nodes.length} node${s(plan.create_nodes.length)}`);
  if (plan.patch_nodes.length) parts.push(`change ${plan.patch_nodes.length} node${s(plan.patch_nodes.length)}`);
  if (plan.create_wires.length) parts.push(`add ${plan.create_wires.length} wire${s(plan.create_wires.length)}`);
  // Removals are named last and named plainly. "Change 3 nodes" reads as editing; this does not.
  if (plan.delete_wires.length) parts.push(`remove ${plan.delete_wires.length} wire${s(plan.delete_wires.length)}`);
  if (plan.delete_nodes.length) parts.push(`DELETE ${plan.delete_nodes.length} node${s(plan.delete_nodes.length)}`);
  return parts.length ? parts.join(", ") : "change nothing — the board already matches";
}

const s = (n: number) => (n === 1 ? "" : "s");

/** The board's own limit: past this the canvas is the bottleneck, not the API. */
export const BOARD_NODE_SOFT_CAP = 200;

/**
 * What the board will hold AFTER this plan, not just what the plan adds.
 *
 * The API's 200-node cap bounds ONE REQUEST, not the project (API, 2026-09-07; §3e's per-project
 * cap is documented but unimplemented). So a board grows without limit an apply at a time, and a
 * user confirming "create 40 nodes" has no way to see they are going from 180 to 220. The delta is
 * what they are approving; the total is what they have to live with.
 */
export function resultingNodeCount(currentNodes: number, plan: ApplyPlan): number {
  return currentNodes + plan.create_nodes.length;
}

export function boardSizeWarning(currentNodes: number, plan: ApplyPlan): string | null {
  const after = resultingNodeCount(currentNodes, plan);
  if (after <= BOARD_NODE_SOFT_CAP) return null;
  return `This takes the board to ${after} nodes. Past ${BOARD_NODE_SOFT_CAP} the canvas gets slow, and nothing on the server stops it growing further.`;
}

/** Does this plan destroy anything? Apply confirms the plan it was shown when so. */
export function planDestroys(plan: ApplyPlan): boolean {
  return plan.delete_nodes.length > 0 || plan.delete_wires.length > 0;
}

/**
 * What each deletion costs, said per node type.
 *
 * One sentence for every type is a sentence people skim. A vault and a ctx node do not lose the
 * same thing, and the whole reason this is in front of the user is that they can still say no.
 */
export function deletionCost(type: NodeType): string {
  switch (type) {
    case "table":
      return "its rows are dropped and cannot be recovered";
    case "vault":
      return "the secrets it holds are destroyed";
    case "chest":
      return "the files it holds are destroyed";
    case "agent":
      return "its messages, logs and stored credential go with it";
    case "ctx":
      return "the markdown it injects is lost";
    case "script":
      return "its source is lost";
    case "endpoint":
      return "its public URL stops answering";
    case "extension":
      // Its only wire is a send into an agent (wire.rs), so losing it is losing that trigger —
      // named explicitly rather than falling into the generic default below, since "capability"
      // undersells what its kind (e.g. a loop) was actually driving.
      return "the agent it messages stops being triggered by it";
    default:
      return "the agents wired to it lose that capability";
  }
}

/** What a patch writes, for a confirm step that says which fields rather than "it changes". */
export function patchSummary(detail: PatchDetail): string {
  const fields = detail.fields.join(", ") || "nothing";
  if (detail.replaced_arrays.length === 0) return fields;
  return `${fields} (${detail.replaced_arrays.join(", ")} replaced as a whole list)`;
}
