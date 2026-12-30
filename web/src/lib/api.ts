"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

/**
 * The only way web/ talks to Wheel: through this app's own server, never to the API directly.
 *
 * `/api/wheel/v1/…` is a same-origin proxy (`src/lib/api-proxy.ts`) that attaches the session on
 * the server and forwards to the API, so the browser holds no token and does not know where the
 * API lives. Project-scoped requests still carry x-project-id; the proxy passes that on.
 *
 * Every path with an id in it is built by `projectPath` (`src/lib/api-paths.ts`): a project id that
 * is not a UUID never becomes a path, and every other id is encoded as a single segment.
 */
import { ApiError, notifyUnauthorized } from "@/lib/auth";
import { projectPath, withQuery } from "@/lib/api-paths";
import type { LogStreamName } from "@/lib/schema";
import { readOutcome, type ApplyGrants, type ApplyOutcome } from "@/lib/board-apply";
import { readInstantiateOutcome, type InstantiateOutcome, type TemplateBoard } from "@/lib/templates";
import type {
  AuthBegin,
  AuthStatus,
  Board,
  CreatedInvite,
  EngineInfo,
  InviteInfo,
  LogLine,
  Member,
  MemberList,
  Message,
  NodeType,
  Position,
  Project,
  ToolFormat,
  ToolOperation,
  WheelNode,
  WireType,
  InjectKey,
} from "@/lib/schema";

const PROXY = "/api/wheel";

interface RequestOptions {
  method?: string;
  body?: unknown;
  /** Raw bytes instead of JSON — used only for chest blob uploads. */
  raw?: BodyInit;
  projectId?: string;
  signal?: AbortSignal;
  /** Set for endpoints that answer with bytes rather than JSON. */
  expect?: "json" | "blob" | "void";
}

/** A path that was refused before it existed answers like the 404 it would have been. */
function refusedPath(): ApiError {
  return new ApiError(404, "not_found", "That's gone, or was never yours.");
}

async function request<T>(path: string | null, opts: RequestOptions = {}): Promise<T> {
  if (path === null) throw refusedPath();
  const headers: Record<string, string> = {};
  if (opts.projectId) headers["x-project-id"] = opts.projectId;
  if (opts.body !== undefined) headers["content-type"] = "application/json";

  let res: Response;
  try {
    res = await fetch(`${PROXY}${path}`, {
      method: opts.method ?? "GET",
      headers,
      credentials: "same-origin",
      body: opts.raw ?? (opts.body !== undefined ? JSON.stringify(opts.body) : undefined),
      signal: opts.signal,
    });
  } catch (cause) {
    if ((cause as Error)?.name === "AbortError") throw cause;
    // The API being down arrives as a 502 from the proxy, with its own message. Failing to fetch
    // at all means this app's server was not reached.
    throw new ApiError(0, "offline", "Can't reach this app's server. Check your connection.");
  }

  // A 401 means the session is dead. Acting on it here — once, centrally — is what turns "every
  // request fails silently" into "you are signed out", wherever the 401 came from.
  if (res.status === 401) notifyUnauthorized();
  if (!res.ok) throw await toApiError(res);
  if (opts.expect === "void" || res.status === 204) return undefined as T;
  if (opts.expect === "blob") return (await res.blob()) as T;
  return (await res.json()) as T;
}

async function toApiError(res: Response): Promise<ApiError> {
  let code = `http_${res.status}`;
  let message = defaultMessage(res.status);
  try {
    const body = (await res.json()) as { error?: { code?: string; message?: string } };
    if (body?.error?.message) message = body.error.message;
    if (body?.error?.code) code = body.error.code;
  } catch {
    /* keep the default */
  }
  return new ApiError(res.status, code, message);
}

function defaultMessage(status: number): string {
  if (status === 401) return "Your session expired. Sign in again.";
  if (status === 403) return "That isn't allowed on this project.";
  if (status === 404) return "That's gone, or was never yours.";
  if (status === 409) return "That conflicts with something already there.";
  // 503 is how the engine reports its own misconfiguration (e.g. started without a vault key).
  // Retrying never fixes that, so this must not suggest it. Used only when the server sends no
  // message of its own; its words always win.
  if (status === 503) return "The engine is not able to serve this right now. This usually needs a fix, not a retry.";
  if (status >= 500) return "The API failed. Try again in a moment.";
  return "That request was rejected.";
}

// ---------------------------------------------------------------- projects (§5)

export const projects = {
  list: () => request<Project[]>("/v1/projects"),
  get: (id: string) => request<Project>(projectPath(id), { projectId: id }),
  create: (name: string) => request<Project>("/v1/projects", { method: "POST", body: { name } }),
  patch: (id: string, patch: { name?: string; capabilities?: { http: boolean } }) =>
    request<Project>(projectPath(id), { method: "PATCH", body: patch, projectId: id }),
  remove: (id: string) => request<void>(projectPath(id), { method: "DELETE", projectId: id, expect: "void" }),
  start: (id: string) => request<Project>(projectPath(id, "start"), { method: "POST", projectId: id }),
  stop: (id: string) => request<Project>(projectPath(id, "stop"), { method: "POST", projectId: id }),
  restart: (id: string) => request<Project>(projectPath(id, "restart"), { method: "POST", projectId: id }),
};

// ---------------------------------------------------------------- membership and invites (§"Membership and invites")

export const members = {
  list: (projectId: string) =>
    request<MemberList>(projectPath(projectId, "members"), { projectId }),
  /** Also how an existing member's tier is changed: the route upserts on `(project, user_id)`. */
  grant: (projectId: string, userId: string, role: import("@/lib/tiers").Tier) =>
    request<Member>(projectPath(projectId, "members"), {
      method: "POST",
      body: { user_id: userId, role },
      projectId,
    }),
  revoke: (projectId: string, userId: string) =>
    request<void>(projectPath(projectId, "members", userId), {
      method: "DELETE",
      projectId,
      expect: "void",
    }),
};

export const invites = {
  list: (projectId: string) =>
    request<InviteInfo[]>(projectPath(projectId, "invites"), { projectId }),
  create: (
    projectId: string,
    body: {
      role: import("@/lib/tiers").Tier;
      email?: string;
      expires_in_days?: number;
      max_uses?: number;
    },
  ) =>
    request<CreatedInvite>(projectPath(projectId, "invites"), {
      method: "POST",
      body,
      projectId,
    }),
  revoke: (projectId: string, inviteId: string) =>
    request<void>(projectPath(projectId, "invites", inviteId), {
      method: "DELETE",
      projectId,
      expect: "void",
    }),
};

/**
 * `POST /api/invites/accept` — not project-scoped, so unlike everything else in this file it does
 * not go through `/api/wheel/...`; see `src/lib/invite-routes.ts` for why that route exists.
 *
 * Deliberately does NOT call `notifyUnauthorized()` on a 401 the way `request()` does elsewhere:
 * the API answers an unusable invite (unknown, expired, revoked, locked to another address) with
 * the same generic 401 it uses for a dead session — distinguishing them would tell a caller which
 * invite links exist. Treating every 401 here as "you're signed out" would misfire on the far more
 * common case (a bad or already-used link) for a page whose entire job is redeeming one. A session
 * that is genuinely dead surfaces normally on this visitor's next request anywhere else in the app.
 */
export async function acceptInvite(token: string): Promise<{ project_id: string; role: string }> {
  let res: Response;
  try {
    res = await fetch("/api/invites/accept", {
      method: "POST",
      headers: { "content-type": "application/json" },
      credentials: "same-origin",
      body: JSON.stringify({ token }),
    });
  } catch {
    throw new ApiError(0, "offline", "Can't reach this app's server. Check your connection.");
  }
  if (!res.ok) throw await toApiError(res);
  return res.json();
}

// ---------------------------------------------------------------- engine, via the API proxy (§4)

/**
 * Apply a builder-emitted board. `dryRun` returns the PLAN the user confirms.
 *
 * Deliberately NOT routed through `request`: that throws on any non-2xx, and a 422 here is a real
 * outcome the user must read (refused, nothing created) rather than an error to surface as a toast.
 * 207 is likewise a 2xx that means PARTIAL, so the caller branches on the body's `applied`, never on
 * the status. See docs/proposals/board-apply-shape.md.
 */
export async function applyBoard(
  projectId: string,
  board: unknown,
  dryRun: boolean,
  /** The consents the user granted, and the plan they granted them against. */
  options: { grants?: ApplyGrants; expectPlan?: string | null } = {},
): Promise<ApplyOutcome> {
  const path = projectPath(projectId, "board", "apply");
  if (path === null) throw refusedPath();
  const res = await fetch(`${PROXY}${path}`, {
    method: "POST",
    headers: { "x-project-id": projectId, "content-type": "application/json" },
    credentials: "same-origin",
    body: JSON.stringify({
      board,
      dry_run: dryRun,
      ...(options.grants ?? {}),
      // Sent whenever we have one: the server requires it for anything destructive, and sending it
      // on every apply means a board that moved is caught rather than quietly re-planned.
      ...(options.expectPlan ? { expect_plan: options.expectPlan } : {}),
    }),
  });
  if (res.status === 401) notifyUnauthorized();
  let body: unknown = null;
  try {
    body = await res.json();
  } catch {
    /* readOutcome copes with an empty body: it reports not-applied rather than inventing success */
  }
  return readOutcome(res.status, body);
}

/**
 * Instantiate a template as a new project: `POST /v1/projects/instantiate`
 * (`docs/proposals/wow-templates-instantiate-route.md`) — create, capability-patch, apply and
 * roll-back-on-failure in one atomic server sequence. `board` is a template's `board` field,
 * unmodified: same `EmittedBoard` shape `applyBoard` already sends.
 *
 * Not routed through `request` for the same reason `applyBoard` isn't: `201`/`207`/`422` are all
 * real outcomes to read, not exceptions to throw. No `x-project-id` — there is no project yet; this
 * call creates one under the caller's own account, same auth boundary as `projects.create`.
 */
export async function instantiateTemplate(
  name: string,
  board: TemplateBoard,
  capabilities?: { http: boolean },
): Promise<InstantiateOutcome> {
  const res = await fetch(`${PROXY}/v1/projects/instantiate`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    credentials: "same-origin",
    body: JSON.stringify({ name, board, capabilities }),
  });
  if (res.status === 401) notifyUnauthorized();
  let body: unknown = null;
  try {
    body = await res.json();
  } catch {
    /* readInstantiateOutcome copes with an empty body: reports rolled_back, never invents success */
  }
  return readInstantiateOutcome(res.status, body);
}

export function engineApi(projectId: string) {
  const p = { projectId };
  const engine = (...segments: string[]) => projectPath(projectId, "engine", "v1", ...segments);

  return {
    board: () => request<Board>(engine("board"), p),

    /** What this engine build can do, including the extension kinds it has registered. */
    info: () => request<EngineInfo>(engine("engine"), p),

    createNode: (input: { name: string; type: NodeType; position: Position; config?: unknown }) =>
      request<WheelNode>(engine("nodes"), { ...p, method: "POST", body: input }),

    patchNode: (nodeId: string, patch: { name?: string; position?: Position; config?: unknown }) =>
      request<WheelNode>(engine("nodes", nodeId), { ...p, method: "PATCH", body: patch }),

    deleteNode: (nodeId: string) =>
      request<void>(engine("nodes", nodeId), { ...p, method: "DELETE", expect: "void" }),

    /** `inject` creates a vault wire in inject mode (task 31); absent leaves the engine's `read`. */
    createWire: (from: string, to: string, type: WireType, inject?: InjectKey[]) =>
      request<{ from: string; to: string; type: WireType }>(engine("wires"), {
        ...p,
        method: "POST",
        body: inject ? { from, to, type, inject } : { from, to, type },
      }),

    /** A vault wire's mode: a key list is inject, `null` is read. 404 `wire_not_found` if it is gone. */
    patchWire: (from: string, to: string, type: WireType, inject: InjectKey[] | null) =>
      request<{ from: string; to: string; type: WireType; inject?: InjectKey[] | null }>(engine("wires"), {
        ...p,
        method: "PATCH",
        body: { from, to, type, inject },
      }),

    deleteWire: (from: string, to: string, type: WireType) =>
      request<void>(engine("wires"), {
        ...p,
        method: "DELETE",
        body: { from, to, type },
        expect: "void",
      }),

    agent: (nodeId: string) => ({
      start: () => request<void>(engine("agents", nodeId, "start"), { ...p, method: "POST" }),
      stop: () => request<void>(engine("agents", nodeId, "stop"), { ...p, method: "POST" }),
      /** Cancel the in-flight turn, keeping the session. */
      interrupt: () =>
        request<{ status: string; session_id?: string | null; interrupted?: boolean }>(engine("agents", nodeId, "interrupt"), {
          ...p,
          method: "POST",
        }),
      restart: () => request<void>(engine("agents", nodeId, "restart"), { ...p, method: "POST" }),
      clear: () => request<void>(engine("agents", nodeId, "clear"), { ...p, method: "POST" }),
      send: (body: string) =>
        request<Message>(engine("agents", nodeId, "send"), { ...p, method: "POST", body: { body } }),
      /**
       * Backfill. `seq` is monotonic per agent and is the resume cursor: the socket has no
       * replay, so on reconnect you ask for everything after the last seq you saw.
       */
      log: (opts: { since?: number; stream?: LogStreamName } = {}) => {
        const q = new URLSearchParams();
        if (opts.since !== undefined) q.set("since", String(opts.since));
        if (opts.stream) q.set("stream", opts.stream);
        return request<{ lines: LogLine[]; next?: number; redacted_streams?: string[] }>(
          withQuery(engine("agents", nodeId, "log"), q),
          p,
        );
      },
      authStatus: () => request<AuthStatus>(engine("agents", nodeId, "auth"), p),
      authBegin: (body?: { mode?: "paste_code" | "device_code" | "api_key" }) =>
        request<AuthBegin>(engine("agents", nodeId, "auth", "begin"), {
          ...p,
          method: "POST",
          body: body ?? {},
        }),
      authComplete: (body: {
        code?: string;
        api_key?: string;
        setup_token?: string;
        codex_auth?: unknown;
        /** Ties a paste-code submission to the `auth/begin` that issued it. */
        session?: string;
        /** Name of a vault to also store this credential in, so peers wired to it inherit it. */
        save_to_vault?: string;
      }) => request<AuthStatus>(engine("agents", nodeId, "auth", "complete"), { ...p, method: "POST", body }),
    }),

    table: (nodeId: string) => ({
      rows: (limit = 50, offset = 0) =>
        request<{ rows: Record<string, unknown>[]; total: number }>(
          withQuery(engine("tables", nodeId, "rows"), new URLSearchParams({ limit: String(limit), offset: String(offset) })),
          p,
        ),
      query: (sql: string) =>
        // PROTOCOL.md: a SQL result is {columns, rows}, rows being positional arrays.
        request<QueryResult>(engine("tables", nodeId, "query"), { ...p, method: "POST", body: { sql } }),
    }),

    chest: (nodeId: string) => {
      const blob = (key: string) => withQuery(engine("chests", nodeId, "blob"), new URLSearchParams({ key }));
      return {
        ls: (prefix = "") =>
          request<{ entries: { key: string; bytes: number; modified_at: string }[] }>(
            withQuery(engine("chests", nodeId, "ls"), new URLSearchParams({ prefix })),
            p,
          ),
        get: (key: string) => request<Blob>(blob(key), { ...p, expect: "blob" }),
        put: (key: string, body: BodyInit) =>
          request<void>(blob(key), { ...p, method: "PUT", raw: body, expect: "void" }),
        remove: (key: string) => request<void>(blob(key), { ...p, method: "DELETE", expect: "void" }),
      };
    },

    /** §3d. The engine is the only spec parser — web never re-implements one. */
    tools: {
      /** Normalized preview for a document that has not been saved to a node yet. */
      preview: (raw: string, format?: ToolFormat) =>
        request<{ operations: ToolOperation[]; base_url?: string; format: ToolFormat }>(engine("tools", "import"), {
          ...p,
          method: "POST",
          body: { raw, format },
        }),

      /** Re-import into an existing node: diffs by method+path and keeps the fills already set. */
      reimport: (nodeId: string, raw: string, format?: ToolFormat) =>
        request<{ operations: ToolOperation[]; added: string[]; removed: string[]; kept: string[] }>(
          engine("tools", nodeId, "import"),
          { ...p, method: "POST", body: { raw, format } },
        ),

      /** Exactly what an agent would see: enabled ops, agent-mode fields only. */
      ops: (nodeId: string) =>
        // `name` is the MCP tool name the engine actually exposes. Taking it from here rather
        // than rebuilding it as `<tool>__<op>` is the point of this endpoint: the UI's "what can
        // the agent do" and the agent's own view are meant to be incapable of drifting, and a
        // name the UI computes can quietly stop matching the one agents call.
        request<{
          tool?: string;
          operations: {
            id: string;
            name?: string;
            summary?: string;
            description?: string;
            input_schema: unknown;
          }[];
        }>(engine("tools", nodeId, "ops"), p),

      /** Run an operation as the user. dry_run returns the equivalent curl instead of sending. */
      call: (nodeId: string, op: string, args: Record<string, unknown>, dryRun = false) =>
        request<{
          status?: number;
          headers?: Record<string, string>;
          body?: unknown;
          curl?: string;
        }>(engine("tools", nodeId, "call"), {
          ...p,
          method: "POST",
          body: { op, args, dry_run: dryRun },
        }),
    },

    /**
     * Vault values are write-only. There is deliberately no getter here — not a missing feature,
     * a guarantee: nothing downstream can render or cache a secret it has no way to fetch.
     */
    deleteSecret: (nodeId: string, key: string) =>
      request<void>(engine("vault", nodeId, key), {
        ...p,
        method: "DELETE",
        expect: "void",
      }),
    putSecret: (nodeId: string, key: string, value: string) =>
      request<void>(engine("vault", nodeId, key), {
        ...p,
        method: "PUT",
        body: { value },
        expect: "void",
      }),
  };
}

export interface QueryResult {
  columns: string[];
  rows: unknown[][];
}

export type EngineApi = ReturnType<typeof engineApi>;
export { ApiError };
