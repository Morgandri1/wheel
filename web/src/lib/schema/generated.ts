/* eslint-disable */
/**
 * GENERATED — do not edit. Run `pnpm gen:types` after the engine re-exports docs/schema.
 * Source: wheel-core via docs/schema/*.json.
 */
/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

export type Timestamp = string;

export type SkipReason = "reserved" | "missing";

/**
 * Lifecycle of an agent node's child process.
 */

export type AgentStatus =
  | "stopped"
  | "starting"
  | "needs_auth"
  | "running"
  | "idle"
  | "parked"
  | "budget_exhausted"
  | "rate_limited"
  | "error";

/**
 * Observed state of an `agent` node.
 */

export interface AgentState {
  /**
   * How close `spend` is to this agent's configured `budget`, if it has one. `None` means no budget is set at all -- distinct from a `Some` with both percentages absent, so a reader does not have to inspect the struct's insides to tell "no budget" from "nothing computed".
   *
   * The ceiling the BOARD sets. `quota` below is the one the ACCOUNT sets, and an agent can be well inside one and stopped by the other.
   */
  budget_status?: BudgetStatus | null;
  /**
   * The vault environment changed after this process started, so it still holds the old one until it next spawns.
   */
  env_pending?: boolean;
  /**
   * Spawns use the agent's `fallback_vault` credential until this moment, because the primary credential's window is closed until then.
   */
  fallback_until?: Timestamp | null;
  /**
   * Where this agent's process lives: `"cloud"`, a local runner id, or `None` for **unhosted** — a first-class alarming state, not an absence (§3e). An agent nobody can run is a broken agent and the UI says so.
   */
  hosted_on?: string | null;
  last_activity?: Timestamp | null;
  last_error?: string | null;
  /**
   * Messages persisted but not yet delivered into the child.
   */
  queued_messages?: number;
  /**
   * The last usage window the harness reported, whatever its status.
   */
  quota?: QuotaWindow | null;
  /**
   * While `rate_limited`: when the harness said the window resets. `None` means it did not say, and `resume_at` is a backoff instead.
   */
  resets_at?: Timestamp | null;
  /**
   * While `rate_limited`: when the engine will resume delivery by itself.
   */
  resume_at?: Timestamp | null;
  /**
   * The harness's own session identifier for the current session. Changes on every start and on every `ephemeral_context` clear.
   */
  session_id?: string | null;
  /**
   * Vault keys the last spawn left out of the environment.
   */
  skipped_env?: SkippedEnv[];
  /**
   * Observed spend, from the harness's usage events. Drives `budget`.
   */
  spend?: Spend | null;
  status: AgentStatus;
}

/**
 * docs/wow-agent-brief.md #6: the same budget-proximity numbers `GET /v1/cli/usage` gives an agent about itself, surfaced on `GET /v1/board` for the UI -- one computation, two callers, so the CLI and the board can never disagree about what "80% of budget" means.
 */

export interface BudgetStatus {
  max_turns?: number | null;
  max_usd?: number | null;
  pct_of_max_turns?: number | null;
  pct_of_max_usd?: number | null;
}

/**
 * A usage window as the harness reported it (`rate_limit_event`).
 */

export interface QuotaWindow {
  observed_at: Timestamp;
  resets_at?: Timestamp | null;
  /**
   * `allowed`, `allowed_warning`, `rejected`, or whatever the harness sent.
   */
  status: string;
  /**
   * 0.0-1.0 of the window consumed.
   */
  utilization?: number | null;
  /**
   * Which window, e.g. `five_hour` or `seven_day`.
   */
  window?: string | null;
}

/**
 * One vault key a child was not given. Names only, never the value.
 */

export interface SkippedEnv {
  key: string;
  reason: SkipReason;
  /**
   * The vault node's name.
   */
  vault: string;
}

/**
 * Accumulated cost for an agent's current lifetime.
 */

export interface Spend {
  turns?: number;
  usd?: number;
}

/**
 * How an agent's harness can be authenticated headlessly (`POST /v1/agents/:id/auth/begin`).
 */

export type AuthMode = "device_code" | "paste_code" | "api_key";

export interface AuthBegin {
  /**
   * Human-readable steps for the UI to render verbatim.
   */
  instructions: string;
  mode: AuthMode;
  /**
   * Opaque handle tying `auth/complete` to this `auth/begin`.
   */
  session: string;
  url?: string | null;
  user_code?: string | null;
}

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * What kind of credential an agent node holds.
 *
 * Distinct from [`AuthMode`], which is how a credential is *obtained*. The difference matters because the kind decides which environment variable carries it to the child, and the two Anthropic credentials are not interchangeable in that envelope.
 */

export type CredentialKind = "api_key" | "oauth_token" | "oauth_session" | "env";

/**
 * Whether an agent's harness currently holds usable credentials (`GET /v1/agents/:id/auth`).
 */

export interface AuthStatus {
  /**
   * Display-only account identifier (e.g. an email). Never a token.
   */
  account?: string | null;
  /**
   * Whether credentials are STORED. Not whether they work: only the harness's own probe can say that, and claiming otherwise would tell an operator they are fine right up until the first request fails.
   */
  authenticated: boolean;
  /**
   * When the stored credential stops working, if it is the kind that does.
   *
   * `None` means durable OR unknown -- those are not the same thing, and the engine will not guess. A session credential copied into a vault expires for every agent reading that vault at once, so the UI needs this to say "re-login by ..." before it lapses rather than after.
   */
  expires_at?: Timestamp | null;
  /**
   * Which kind of credential is stored, or `null` when there is none.
   */
  mode?: CredentialKind | null;
  /**
   * `true` when the engine renews this credential itself before `expires_at`, so the deadline is not the operator's to meet. Omitted when it does not.
   */
  refreshable?: boolean | null;
  /**
   * For `mode: "env"`, the name of the vault node supplying it. Never the value.
   */
  source?: string | null;
  /**
   * Something the operator must act on before the credential stops working — e.g. the last automatic refresh failed. Shown BEFORE the agent is refused, not after.
   */
  warning?: string | null;
}

/**
 * Per-project capabilities, toggled by the owner through the API.
 */

export interface Capabilities {
  /**
   * Public ingress at `/p/<project_id>/*` is served only when this is true.
   */
  http?: boolean;
}

/**
 * How an endpoint authenticates inbound public requests (§3, M2).
 *
 * Internally tagged so the two shapes are structurally distinct: `bearer` cannot exist without a `vault_ref`, and `none` cannot carry one.
 */

export type EndpointAuth =
  | {
      mode: "none";
    }
  | {
      mode: "bearer";
      vault_ref: string;
    };

/**
 * Which extension provides a kind, e.g. `wheel.std`.
 */

export type ExtensionId = string;

/**
 * A node kind within an extension, e.g. `loop`.
 */

export type KindId = string;

/**
 * The eight node types.
 */

export type NodeType =
  | "agent"
  | "ctx"
  | "table"
  | "endpoint"
  | "script"
  | "mcp"
  | "vault"
  | "chest"
  | "tool"
  | "extension";

/**
 * What a wire permits. Wires are directional and stored on the *source* node.
 */

export type WireType = "read" | "write" | "send";

/**
 * The capabilities of a running engine, as deployed.
 *
 * Node configs reject unknown fields, so a client checks `features` before sending an optional one. Clients ignore fields they do not know.
 */

export interface EngineInfo {
  /**
   * The control-plane contract version, `v1`.
   */
  api_version: string;
  /**
   * The commit this binary was built from, or `unknown` for an unstamped build.
   */
  build: string;
  /**
   * Stable ids of the capabilities this deployment honours. Clients ignore ids they do not know.
   */
  features: string[];
  /**
   * Harnesses this build can run. A modelled harness without a driver is absent.
   */
  harnesses: string[];
  /**
   * Extension node kinds this engine can run. An `extension` node of any other kind is inert.
   */
  node_kinds?: NodeKindSpec[];
  /**
   * Spawn profiles this build supports.
   */
  profiles: string[];
  /**
   * The engine crate version, compiled in.
   */
  version: string;
}

/**
 * What an engine advertises about a registered kind.
 */

export interface NodeKindSpec {
  actions?: string[];
  display_name: string;
  extension: ExtensionId;
  kind: KindId;
  /**
   * JSON Schema for `settings`, for building a form. The engine's own validation is the authority.
   */
  settings_schema: {
    [k: string]: unknown;
  };
  version: number;
  /**
   * A subset of the cells the wire matrix allows from an `extension` node.
   */
  wires?: KindWire[];
}

/**
 * A wire cell a kind uses, from its own node to a node of type `to`.
 */

export interface KindWire {
  to: NodeType;
  type: WireType;
}

/**
 * The uniform error body used by both the host and the engine.
 */

export interface ErrorBody {
  error: ErrorDetail;
}

export interface ErrorDetail {
  /**
   * Stable machine-readable code, e.g. `wire_denied`, `not_found`.
   */
  code: string;
  message: string;
}

/**
 * Events pushed to `/v1/events` subscribers.
 */

export type Event =
  | {
      node_id: string;
      state: NodeState;
      type: "node.state";
    }
  | {
      message: Message;
      type: "message";
    }
  | {
      line: LogLine;
      type: "log";
    }
  | {
      at: Timestamp;
      type: "board.changed";
    }
  | {
      denial: WireDenial;
      type: "wire.denied";
    }
  | {
      hint: string;
      type: "lagged";
    };

/**
 * `state` as reported next to a node on `GET /v1/board`. Only agent nodes currently carry state; the enum leaves room for others (e.g. table row counts) without a breaking change.
 */

export type NodeState = {
  /**
   * How close `spend` is to this agent's configured `budget`, if it has one. `None` means no budget is set at all -- distinct from a `Some` with both percentages absent, so a reader does not have to inspect the struct's insides to tell "no budget" from "nothing computed".
   *
   * The ceiling the BOARD sets. `quota` below is the one the ACCOUNT sets, and an agent can be well inside one and stopped by the other.
   */
  budget_status?: BudgetStatus | null;
  /**
   * The vault environment changed after this process started, so it still holds the old one until it next spawns.
   */
  env_pending?: boolean;
  /**
   * Spawns use the agent's `fallback_vault` credential until this moment, because the primary credential's window is closed until then.
   */
  fallback_until?: Timestamp | null;
  /**
   * Where this agent's process lives: `"cloud"`, a local runner id, or `None` for **unhosted** — a first-class alarming state, not an absence (§3e). An agent nobody can run is a broken agent and the UI says so.
   */
  hosted_on?: string | null;
  kind: "agent";
  last_activity?: Timestamp | null;
  last_error?: string | null;
  /**
   * Messages persisted but not yet delivered into the child.
   */
  queued_messages?: number;
  /**
   * The last usage window the harness reported, whatever its status.
   */
  quota?: QuotaWindow | null;
  /**
   * While `rate_limited`: when the harness said the window resets. `None` means it did not say, and `resume_at` is a backoff instead.
   */
  resets_at?: Timestamp | null;
  /**
   * While `rate_limited`: when the engine will resume delivery by itself.
   */
  resume_at?: Timestamp | null;
  /**
   * The harness's own session identifier for the current session. Changes on every start and on every `ephemeral_context` clear.
   */
  session_id?: string | null;
  /**
   * Vault keys the last spawn left out of the environment.
   */
  skipped_env?: SkippedEnv[];
  /**
   * Observed spend, from the harness's usage events. Drives `budget`.
   */
  spend?: Spend | null;
  status: AgentStatus;
};

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * Lifecycle of an agent node's child process.
 */

/**
 * Who sent a message. The `type` rendered into the envelope comes from here and is **engine-generated** — a body can never forge it (§3c#5).
 */

export type MessageSender =
  | {
      id: string;
      kind: "node";
      name: NodeName;
      type: NodeType;
    }
  | {
      kind: "user";
    }
  | {
      kind: "system";
    };

/**
 * A node's unique, addressable name. Reserved: user, wheel, system, engine.
 */

export type NodeName = string;

/**
 * The eight node types.
 */

/**
 * Delivery state (§3c#4). Strictly forward-moving.
 */

export type MessageState = "queued" | "delivered" | "consumed" | "undeliverable";

/**
 * Where a log line came from.
 */

export type LogStream = ("stdout" | "stderr") | "engine" | "transcript";

/**
 * What a wire permits. Wires are directional and stored on the *source* node.
 */

/**
 * docs/wow-agent-brief.md #6: the same budget-proximity numbers `GET /v1/cli/usage` gives an agent about itself, surfaced on `GET /v1/board` for the UI -- one computation, two callers, so the CLI and the board can never disagree about what "80% of budget" means.
 */

/**
 * A usage window as the harness reported it (`rate_limit_event`).
 */

/**
 * One vault key a child was not given. Names only, never the value.
 */

/**
 * Accumulated cost for an agent's current lifetime.
 */

/**
 * A message row, persisted before any delivery is attempted.
 */

export interface Message {
  body: string;
  /**
   * Byte length of `body`.
   */
  bytes: number;
  consumed_at?: Timestamp | null;
  created_at: Timestamp;
  delivered_at?: Timestamp | null;
  from: MessageSender;
  id: string;
  /**
   * Why this message is still `queued`. Never a reason to truncate it (§3c#11).
   */
  last_error?: string | null;
  /**
   * The Wheel principal who asked for this message, when a person did.
   *
   * Set only on the engine control plane, from the `x-wheel-actor-id` header the API adds after stripping anything the client sent under that namespace. It is `None` on the node-token plane and on public ingress, deliberately: an agent cannot assert an actor, and an anonymous webhook has none.
   *
   * **Known limit (ADVERSARY 037).** An agent that lifts `WHEEL_ENGINE_SECRET` from the engine's environ can call the control plane as the host and set this to anything. That is forged attribution and it closes with per-node uids, not here. An agent that merely steals a *sibling's node token* reaches the CLI plane, where the header is ignored — so that failure is missing attribution rather than forged, which is the better of the two.
   *
   * **Masked for a guest, on two of its three surfaces.** Under `jwks` this field IS the asking principal, which for an email-shaped `sub` is a real email — the same risk shape the roster masks a member's display email for (`wheel_core::mask_identifier`). `GET /v1/agents/:id/inbox[/:id]` and `Event::Message` over `GET /v1/events` both mask it for a guest viewing anyone's message but their own (`wheel-engine`'s `api::actor::mask_message_for_tier`). The third surface, `LogStream::Transcript` (`event.rs`), does NOT mask it: `on_behalf_of` only reaches that stream already baked into an `<AgentPrompt on_behalf_of="...">` attribute of rendered free text, and that stream's whole reason to exist is being the exact bytes the engine wrote — regexing an attribute out of it would break the guarantee the transcript view exists to keep. A deliberate exception, not an oversight.
   */
  on_behalf_of?: string | null;
  /**
   * `true` when the caller's tier may not read this message's `body` and it has been replaced (finding 062). Everything else — `id`, `from`, `to`, `state`, `bytes`, `sha256`, the timestamps — is the real value. Absent when `false`, so an unredacted message is byte-identical to what it was before this field existed.
   */
  redacted?: boolean;
  /**
   * Threading (§3c#9): the message this one replies to.
   */
  reply_to?: string | null;
  /**
   * Lowercase hex SHA-256 of `body` as sent, so the sender can prove what arrived is what was sent (§3c#3).
   */
  sha256: string;
  state: MessageState;
  /**
   * Target agent node id.
   */
  to: string;
}

/**
 * One line of agent output. `seq` is monotonic per agent and is the cursor used by `GET /v1/agents/:id/log?since=<seq>`.
 */

export interface LogLine {
  at: Timestamp;
  node_id: string;
  seq: number;
  stream: LogStream;
  text: string;
}

/**
 * A denied capability check, surfaced so the UI can show *why* an agent's call failed and so red-team/QA can assert on it.
 */

export interface WireDenial {
  at: Timestamp;
  from: string;
  reason: string;
  required: WireType;
  /**
   * Target as the caller named it — may not resolve to a node at all.
   */
  target: string;
}

/**
 * Which extension provides a kind, e.g. `wheel.std`.
 */

/**
 * A node kind within an extension, e.g. `loop`.
 */

/**
 * Config of an `extension` node. `extension`, `kind` and `version` are fixed at creation.
 */

export interface ExtensionConfig {
  extension: ExtensionId;
  kind: KindId;
  settings?: {
    [k: string]: unknown;
  };
  /**
   * Version of this kind's settings, from 1.
   */
  version: number;
}

export type Apply = "restart" | "live";

export type Flag = never;

export type Scope = "host" | "project";

export type Stage = "off" | "beta" | "on";

/**
 * A flag as reported to clients.
 */

export interface FlagState {
  apply: Apply;
  enabled: boolean;
  introduced_in: string;
  name: Flag;
  scope: Scope;
  stage: Stage;
  summary: string;
}

/**
 * Which sandbox implementation the host is running.
 *
 * This is the HOST's contract, and the host owns it: the backend it runs is named here so a client can branch on it, and the enum is what makes that branch type-checked rather than a string comparison that accepts anything.
 */

export type SandboxBackend = "docker" | "process";

/**
 * `GET /host/v1/healthz`
 */

export interface HostHealth {
  ok: boolean;
  projects_running: number;
  sandbox_backend: SandboxBackend;
}

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * Where a log line came from.
 */

/**
 * One line of agent output. `seq` is monotonic per agent and is the cursor used by `GET /v1/agents/:id/log?since=<seq>`.
 */

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * Who sent a message. The `type` rendered into the envelope comes from here and is **engine-generated** — a body can never forge it (§3c#5).
 */

/**
 * A node's unique, addressable name. Reserved: user, wheel, system, engine.
 */

/**
 * The eight node types.
 */

/**
 * Delivery state (§3c#4). Strictly forward-moving.
 */

/**
 * A message row, persisted before any delivery is attempted.
 */

/**
 * Per-type configuration, adjacently tagged so that it serializes as the contract's `"type": <t>, "config": {...}` pair.
 */

export type NodeConfig =
  | {
      config: AgentConfig;
      type: "agent";
    }
  | {
      config: CtxConfig;
      type: "ctx";
    }
  | {
      config: TableConfig;
      type: "table";
    }
  | {
      config: EndpointConfig;
      type: "endpoint";
    }
  | {
      config: ScriptConfig;
      type: "script";
    }
  | {
      config: McpConfig;
      type: "mcp";
    }
  | {
      config: VaultConfig;
      type: "vault";
    }
  | {
      config: ChestConfig;
      type: "chest";
    }
  | {
      config: ToolConfig;
      type: "tool";
    }
  | {
      config: ExtensionConfig;
      type: "extension";
    };

/**
 * Which CLI backs an agent node.
 */

export type Harness = "claude" | "codex";

/**
 * A sqlite-safe identifier (table column name).
 */

export type Ident = string;

/**
 * Column type of a `table` node, mapped onto a sqlite storage class.
 */

export type ColumnType = ("text" | "integer" | "real" | "blob") | "json";

/**
 * How an endpoint authenticates inbound public requests (§3, M2).
 *
 * Internally tagged so the two shapes are structurally distinct: `bearer` cannot exist without a `vault_ref`, and `none` cannot carry one.
 */

export type HttpMethod = "GET" | "POST" | "PUT" | "DELETE";

/**
 * What an endpoint returns to the HTTP caller.
 */

export type ResponseMode = "ack" | "script";

export type ScriptLanguage = "python" | "ts" | "js";

/**
 * MCP server config, tagged by transport.
 *
 * Modelled as an enum rather than a struct of optionals so that "stdio requires command", "http requires url" and "never both" are *structural* — they hold in the exported JSON Schema and in the Rust type, not only in a runtime check the API might forget to call. The JSON shape is unchanged: `{"transport":"stdio","command":...}`.
 */

export type McpConfig =
  | {
      args?: string[] | null;
      command: string;
      env?: {
        [k: string]: string;
      } | null;
      transport: "stdio";
    }
  | {
      env?: {
        [k: string]: string;
      } | null;
      transport: "http";
      url: string;
    };

/**
 * What kind of tool a `tool` node is (§3d / §3e).
 */

export type ToolKind = "http" | "email";

/**
 * Methods a tool operation may use. Deliberately a separate enum from [`crate::node::HttpMethod`]: `endpoint` nodes are contractually limited to GET/POST/PUT/DELETE (§3), while imported specs routinely contain PATCH and HEAD. Sharing one enum would silently widen the endpoint contract.
 */

export type ToolMethod = "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS";

/**
 * How a field is filled when the operation is called (§3d).
 */

export type FillMode = "agent" | "static" | "vault" | "hidden";

/**
 * Where a parameter goes in the HTTP request.
 */

export type ParamLocation = "header" | "path" | "query" | "cookie" | "body";

/**
 * The document format a tool node was imported from.
 */

export type ToolFormat = ("openapi" | "swagger2" | "postman" | "insomnia") | "manual";

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * Which extension provides a kind, e.g. `wheel.std`.
 */

/**
 * A node kind within an extension, e.g. `loop`.
 */

export interface AgentConfig {
  /**
   * Spend ceiling. On reach, the engine stops the agent with `status: budget_exhausted`.
   */
  budget?: Budget | null;
  /**
   * Clear the session after every completed turn, re-applying the system prompt and ctx injections, before draining the next queued message.
   */
  ephemeral_context?: boolean;
  /**
   * A vault this agent already has a `read` wire to, whose credential it runs on while its own credential's usage window is closed. Refused at config time if the wire is missing, and re-checked at every spawn.
   */
  fallback_vault?: string | null;
  harness: Harness;
  /**
   * Stop the process after this long idle and resume the session on the next message (§3c#14 idle parking). `None` uses [`DEFAULT_IDLE_TIMEOUT_SECS`]; `Some(0)` disables parking.
   */
  idle_timeout_secs?: number | null;
  /**
   * Harness-specific model id. `None` = the CLI's own default.
   */
  model?: string | null;
  /**
   * Start this agent when the container starts.
   */
  run_on_startup?: boolean;
  /**
   * Appended to the harness's own system prompt, then followed by the markdown of every `ctx` node wired `send` into this agent.
   */
  system_prompt: string;
  /**
   * Working copies the engine materialises before the child starts (§3e). The child's cwd is the first one.
   */
  workspaces?: Workspace[];
}

/**
 * Per-agent spend ceiling (§3e). Either field may be set independently.
 */

export interface Budget {
  max_turns?: number | null;
  max_usd?: number | null;
}

/**
 * One working copy for an agent, materialised by the engine.
 *
 * This exists because agents were doing it themselves. Every agent that needed a repository ran its own `git clone`, each in its own way, and the shortest form that works — `https://<token>@github.com/...` — wrote a live credential into `.git/config` on the production volume (finding 036). It also cost a full copy of the repository per agent, which is how three agents filled a 4.6 GB volume.
 */

export interface Workspace {
  /**
   * Where the contents come from. Absent = an empty directory.
   */
  git?: GitSource | null;
  /**
   * Directory under the agent's workspace root. Relative, no `..`.
   */
  path: string;
}

/**
 * A git repository to materialise a [`Workspace`] from.
 */

export interface GitSource {
  /**
   * Branch, tag or commit to check out. `None` = the remote's HEAD.
   */
  ref?: string | null;
  /**
   * Clone URL, with NO credentials in it. A URL carrying `user:password@` is refused: that is the shape that leaked, and accepting it here would write it to `.git/config` exactly as before.
   */
  url: string;
  /**
   * `<vault>/<key>` naming the credential to authenticate with. `None` = any git token the agent's wired vaults already export.
   */
  vault_ref?: string | null;
}

export interface CtxConfig {
  markdown: string;
}

export interface TableConfig {
  columns: Column[];
}

export interface Column {
  /**
   * Validated with a sqlite-safe charset so it is safe to quote into DDL. Unlike a node name this may be `user`, `system`, ... — the node reserved-name list is about message addressing, not columns.
   */
  name: Ident;
  type: ColumnType;
}

export interface EndpointConfig {
  auth?: EndpointAuth;
  method: HttpMethod;
  /**
   * Leading slash, no `..`. Validated by [`crate::validate::validate_endpoint_path`], and constrained in the exported schema so the static gate catches it too.
   */
  path: string;
  response_mode: ResponseMode;
}

export interface ScriptConfig {
  language: ScriptLanguage;
  source: string;
  timeout_secs?: number | null;
}

/**
 * Vault config carries only the *key names*. Values are write-only through `PUT /v1/vault/:id/:key`, stored encrypted, and never returned by `GET /v1/board`.
 */

export interface VaultConfig {
  keys: string[];
}

/**
 * Chest has no configuration; its content lives on disk under `/data/chest/<node_id>/` and is indexed in sqlite.
 */

export interface ChestConfig {}

export interface ToolConfig {
  /**
   * Absolute `http(s)` origin every operation is resolved against.
   */
  base_url: string;
  kind: ToolKind;
  operations?: ToolOperation[];
  source: ToolSource;
}

/**
 * One callable operation. Exposed over MCP as `<tool name>__<id>`.
 */

export interface ToolOperation {
  enabled?: boolean;
  /**
   * Stable identifier, unique within the node. Charset is restricted because it is concatenated into an MCP tool name.
   */
  id: string;
  method: ToolMethod;
  params?: ToolParam[];
  /**
   * Path template relative to `base_url`, e.g. `/users/{id}`.
   */
  path: string;
  summary?: string | null;
}

export interface ToolParam {
  description?: string | null;
  fill?: Fill;
  location: ParamLocation;
  name: string;
  required?: boolean;
  /**
   * JSON Schema fragment for this field, used to build the MCP input schema.
   */
  schema?: {
    [k: string]: unknown;
  };
}

/**
 * How one field is filled. `value`/`vault_ref` are meaningful only for their corresponding mode; [`crate::validate::validate_config`] enforces that.
 */

export interface Fill {
  mode: FillMode;
  value?: string | null;
  /**
   * `<vault node name>/<key>`.
   */
  vault_ref?: string | null;
}

/**
 * Where a tool node's operations came from.
 *
 * `raw` is retained deliberately: §3d rule 5 requires re-import to diff operations by `method+path` and keep existing fills, and you cannot diff against a previous spec that was never stored.
 */

export interface ToolSource {
  format: ToolFormat;
  imported_at: Timestamp;
  /**
   * The document as imported. Empty for `manual`.
   */
  raw?: string;
}

/**
 * Config of an `extension` node. `extension`, `kind` and `version` are fixed at creation.
 */

/**
 * Which extension provides a kind, e.g. `wheel.std`.
 */

/**
 * A node kind within an extension, e.g. `loop`.
 */

/**
 * The eight node types.
 */

/**
 * What a wire permits. Wires are directional and stored on the *source* node.
 */

/**
 * What an engine advertises about a registered kind.
 */

/**
 * A wire cell a kind uses, from its own node to a node of type `to`.
 */

/**
 * `state` as reported next to a node on `GET /v1/board`. Only agent nodes currently carry state; the enum leaves room for others (e.g. table row counts) without a breaking change.
 */

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * Lifecycle of an agent node's child process.
 */

/**
 * docs/wow-agent-brief.md #6: the same budget-proximity numbers `GET /v1/cli/usage` gives an agent about itself, surfaced on `GET /v1/board` for the UI -- one computation, two callers, so the CLI and the board can never disagree about what "80% of budget" means.
 */

/**
 * A usage window as the harness reported it (`rate_limit_event`).
 */

/**
 * One vault key a child was not given. Names only, never the value.
 */

/**
 * Accumulated cost for an agent's current lifetime.
 */

/**
 * The eight node types.
 */

/**
 * A node plus its observed state: `GET /v1/board` returns `{ ...node, state }`.
 *
 * `state` is always present and is **null for non-agent node types** — not omitted.
 */

export type NodeWithState = {
  id: string;
  name: NodeName;
  position: Position;
  state?: NodeState | null;
  /**
   * OUTGOING wires only.
   */
  wires?: Wire[];
} & (
  | {
      config: AgentConfig;
      type: "agent";
    }
  | {
      config: CtxConfig;
      type: "ctx";
    }
  | {
      config: TableConfig;
      type: "table";
    }
  | {
      config: EndpointConfig;
      type: "endpoint";
    }
  | {
      config: ScriptConfig;
      type: "script";
    }
  | {
      config: McpConfig;
      type: "mcp";
    }
  | {
      config: VaultConfig;
      type: "vault";
    }
  | {
      config: ChestConfig;
      type: "chest";
    }
  | {
      config: ToolConfig;
      type: "tool";
    }
  | {
      config: ExtensionConfig;
      type: "extension";
    }
);

/**
 * A node's unique, addressable name. Reserved: user, wheel, system, engine.
 */

/**
 * `state` as reported next to a node on `GET /v1/board`. Only agent nodes currently carry state; the enum leaves room for others (e.g. table row counts) without a breaking change.
 */

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * Lifecycle of an agent node's child process.
 */

/**
 * What a wire permits. Wires are directional and stored on the *source* node.
 */

/**
 * Which CLI backs an agent node.
 */

/**
 * A sqlite-safe identifier (table column name).
 */

/**
 * Column type of a `table` node, mapped onto a sqlite storage class.
 */

/**
 * How an endpoint authenticates inbound public requests (§3, M2).
 *
 * Internally tagged so the two shapes are structurally distinct: `bearer` cannot exist without a `vault_ref`, and `none` cannot carry one.
 */

/**
 * What an endpoint returns to the HTTP caller.
 */

/**
 * MCP server config, tagged by transport.
 *
 * Modelled as an enum rather than a struct of optionals so that "stdio requires command", "http requires url" and "never both" are *structural* — they hold in the exported JSON Schema and in the Rust type, not only in a runtime check the API might forget to call. The JSON shape is unchanged: `{"transport":"stdio","command":...}`.
 */

/**
 * What kind of tool a `tool` node is (§3d / §3e).
 */

/**
 * Methods a tool operation may use. Deliberately a separate enum from [`crate::node::HttpMethod`]: `endpoint` nodes are contractually limited to GET/POST/PUT/DELETE (§3), while imported specs routinely contain PATCH and HEAD. Sharing one enum would silently widen the endpoint contract.
 */

/**
 * How a field is filled when the operation is called (§3d).
 */

/**
 * Where a parameter goes in the HTTP request.
 */

/**
 * The document format a tool node was imported from.
 */

/**
 * Which extension provides a kind, e.g. `wheel.std`.
 */

/**
 * A node kind within an extension, e.g. `loop`.
 */

/**
 * Board coordinates: a cell, not a measurement (ARCHITECTURE.md "Position is an integer cell", operator ruling 2026-09-06).
 *
 * Accepts any JSON number on the way in -- an existing client mid-drag still sends floats -- but rounds to the nearest cell and clamps to `i16::MIN..= i16::MAX` before it is ever stored, compared, or serialised back out. That clamp-on-write is why the fields are `i16` rather than `f64`: it makes "already a valid cell" a property of the type instead of something every reader has to re-check.
 */

export interface Position {
  x: number;
  y: number;
}

/**
 * docs/wow-agent-brief.md #6: the same budget-proximity numbers `GET /v1/cli/usage` gives an agent about itself, surfaced on `GET /v1/board` for the UI -- one computation, two callers, so the CLI and the board can never disagree about what "80% of budget" means.
 */

/**
 * A usage window as the harness reported it (`rate_limit_event`).
 */

/**
 * One vault key a child was not given. Names only, never the value.
 */

/**
 * Accumulated cost for an agent's current lifetime.
 */

/**
 * An outgoing wire, as stored on its source node (`Node::wires`).
 */

export interface Wire {
  /**
   * On a vault wire: absent is `read` mode, every value, `secret get` included. A list is `inject` mode: only these, as environment variables (for a tool, only these may its fills name).
   */
  inject?: InjectKey[] | null;
  /**
   * Target node id.
   */
  to: string;
  type: WireType;
}

/**
 * One vault key an `inject` wire selects.
 */

export interface InjectKey {
  /**
   * The variable it arrives as, when not the key itself.
   */
  env?: string | null;
  /**
   * The key in the vault.
   */
  key: string;
}

/**
 * Per-agent spend ceiling (§3e). Either field may be set independently.
 */

/**
 * One working copy for an agent, materialised by the engine.
 *
 * This exists because agents were doing it themselves. Every agent that needed a repository ran its own `git clone`, each in its own way, and the shortest form that works — `https://<token>@github.com/...` — wrote a live credential into `.git/config` on the production volume (finding 036). It also cost a full copy of the repository per agent, which is how three agents filled a 4.6 GB volume.
 */

/**
 * A git repository to materialise a [`Workspace`] from.
 */

/**
 * Vault config carries only the *key names*. Values are write-only through `PUT /v1/vault/:id/:key`, stored encrypted, and never returned by `GET /v1/board`.
 */

/**
 * Chest has no configuration; its content lives on disk under `/data/chest/<node_id>/` and is indexed in sqlite.
 */

/**
 * One callable operation. Exposed over MCP as `<tool name>__<id>`.
 */

/**
 * How one field is filled. `value`/`vault_ref` are meaningful only for their corresponding mode; [`crate::validate::validate_config`] enforces that.
 */

/**
 * Where a tool node's operations came from.
 *
 * `raw` is retained deliberately: §3d rule 5 requires re-import to diff operations by `method+path` and keep existing fills, and you cannot diff against a previous spec that was never stored.
 */

/**
 * Config of an `extension` node. `extension`, `kind` and `version` are fixed at creation.
 */

/**
 * A board node.
 *
 * `type` and `config` come from the flattened [`NodeConfig`]; [`Node::node_type`] reads the tag back.
 */

export type Node = {
  id: string;
  name: NodeName;
  position: Position;
  /**
   * OUTGOING wires only.
   */
  wires?: Wire[];
} & (
  | {
      config: AgentConfig;
      type: "agent";
    }
  | {
      config: CtxConfig;
      type: "ctx";
    }
  | {
      config: TableConfig;
      type: "table";
    }
  | {
      config: EndpointConfig;
      type: "endpoint";
    }
  | {
      config: ScriptConfig;
      type: "script";
    }
  | {
      config: McpConfig;
      type: "mcp";
    }
  | {
      config: VaultConfig;
      type: "vault";
    }
  | {
      config: ChestConfig;
      type: "chest";
    }
  | {
      config: ToolConfig;
      type: "tool";
    }
  | {
      config: ExtensionConfig;
      type: "extension";
    }
);

/**
 * A node's unique, addressable name. Reserved: user, wheel, system, engine.
 */

/**
 * What a wire permits. Wires are directional and stored on the *source* node.
 */

/**
 * Which CLI backs an agent node.
 */

/**
 * A sqlite-safe identifier (table column name).
 */

/**
 * Column type of a `table` node, mapped onto a sqlite storage class.
 */

/**
 * How an endpoint authenticates inbound public requests (§3, M2).
 *
 * Internally tagged so the two shapes are structurally distinct: `bearer` cannot exist without a `vault_ref`, and `none` cannot carry one.
 */

/**
 * What an endpoint returns to the HTTP caller.
 */

/**
 * MCP server config, tagged by transport.
 *
 * Modelled as an enum rather than a struct of optionals so that "stdio requires command", "http requires url" and "never both" are *structural* — they hold in the exported JSON Schema and in the Rust type, not only in a runtime check the API might forget to call. The JSON shape is unchanged: `{"transport":"stdio","command":...}`.
 */

/**
 * What kind of tool a `tool` node is (§3d / §3e).
 */

/**
 * Methods a tool operation may use. Deliberately a separate enum from [`crate::node::HttpMethod`]: `endpoint` nodes are contractually limited to GET/POST/PUT/DELETE (§3), while imported specs routinely contain PATCH and HEAD. Sharing one enum would silently widen the endpoint contract.
 */

/**
 * How a field is filled when the operation is called (§3d).
 */

/**
 * Where a parameter goes in the HTTP request.
 */

/**
 * The document format a tool node was imported from.
 */

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * Which extension provides a kind, e.g. `wheel.std`.
 */

/**
 * A node kind within an extension, e.g. `loop`.
 */

/**
 * Board coordinates: a cell, not a measurement (ARCHITECTURE.md "Position is an integer cell", operator ruling 2026-09-06).
 *
 * Accepts any JSON number on the way in -- an existing client mid-drag still sends floats -- but rounds to the nearest cell and clamps to `i16::MIN..= i16::MAX` before it is ever stored, compared, or serialised back out. That clamp-on-write is why the fields are `i16` rather than `f64`: it makes "already a valid cell" a property of the type instead of something every reader has to re-check.
 */

/**
 * An outgoing wire, as stored on its source node (`Node::wires`).
 */

/**
 * One vault key an `inject` wire selects.
 */

/**
 * Per-agent spend ceiling (§3e). Either field may be set independently.
 */

/**
 * One working copy for an agent, materialised by the engine.
 *
 * This exists because agents were doing it themselves. Every agent that needed a repository ran its own `git clone`, each in its own way, and the shortest form that works — `https://<token>@github.com/...` — wrote a live credential into `.git/config` on the production volume (finding 036). It also cost a full copy of the repository per agent, which is how three agents filled a 4.6 GB volume.
 */

/**
 * A git repository to materialise a [`Workspace`] from.
 */

/**
 * Vault config carries only the *key names*. Values are write-only through `PUT /v1/vault/:id/:key`, stored encrypted, and never returned by `GET /v1/board`.
 */

/**
 * Chest has no configuration; its content lives on disk under `/data/chest/<node_id>/` and is indexed in sqlite.
 */

/**
 * One callable operation. Exposed over MCP as `<tool name>__<id>`.
 */

/**
 * How one field is filled. `value`/`vault_ref` are meaningful only for their corresponding mode; [`crate::validate::validate_config`] enforces that.
 */

/**
 * Where a tool node's operations came from.
 *
 * `raw` is retained deliberately: §3d rule 5 requires re-import to diff operations by `method+path` and keep existing fills, and you cannot diff against a previous spec that was never stored.
 */

/**
 * Config of an `extension` node. `extension`, `kind` and `version` are fixed at creation.
 */

/**
 * Board coordinates: a cell, not a measurement (ARCHITECTURE.md "Position is an integer cell", operator ruling 2026-09-06).
 *
 * Accepts any JSON number on the way in -- an existing client mid-drag still sends floats -- but rounds to the nearest cell and clamps to `i16::MIN..= i16::MAX` before it is ever stored, compared, or serialised back out. That clamp-on-write is why the fields are `i16` rather than `f64`: it makes "already a valid cell" a property of the type instead of something every reader has to re-check.
 */

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * Lifecycle of a project's sandbox. Mirrors `Project.status` in §5.
 */

export type SandboxStatus = "stopped" | "starting" | "running" | "error";

/**
 * `GET /host/v1/projects/:id`
 */

export interface SandboxInfo {
  capabilities?: Capabilities;
  id: string;
  last_error?: string | null;
  started_at?: Timestamp | null;
  status: SandboxStatus;
}

/**
 * Per-project capabilities, toggled by the owner through the API.
 */

/**
 * `PUT /host/v1/projects/:id` — idempotent create-or-update of a sandbox record. The API holds these secrets encrypted in Postgres and hands them to the host here; the host is the only process that has them at runtime.
 */

export interface SandboxUpsert {
  capabilities?: Capabilities;
  /**
   * Bearer the host must present to this project's engine control plane.
   */
  engine_secret: string;
  /**
   * Base64 per-project key the engine uses to encrypt vault values at rest.
   */
  vault_key: string;
}

/**
 * Per-project capabilities, toggled by the owner through the API.
 */

/**
 * What kind of tool a `tool` node is (§3d / §3e).
 */

/**
 * Methods a tool operation may use. Deliberately a separate enum from [`crate::node::HttpMethod`]: `endpoint` nodes are contractually limited to GET/POST/PUT/DELETE (§3), while imported specs routinely contain PATCH and HEAD. Sharing one enum would silently widen the endpoint contract.
 */

/**
 * How a field is filled when the operation is called (§3d).
 */

/**
 * Where a parameter goes in the HTTP request.
 */

/**
 * The document format a tool node was imported from.
 */

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * One callable operation. Exposed over MCP as `<tool name>__<id>`.
 */

/**
 * How one field is filled. `value`/`vault_ref` are meaningful only for their corresponding mode; [`crate::validate::validate_config`] enforces that.
 */

/**
 * Where a tool node's operations came from.
 *
 * `raw` is retained deliberately: §3d rule 5 requires re-import to diff operations by `method+path` and keep existing fills, and you cannot diff against a previous spec that was never stored.
 */

/**
 * Methods a tool operation may use. Deliberately a separate enum from [`crate::node::HttpMethod`]: `endpoint` nodes are contractually limited to GET/POST/PUT/DELETE (§3), while imported specs routinely contain PATCH and HEAD. Sharing one enum would silently widen the endpoint contract.
 */

/**
 * How a field is filled when the operation is called (§3d).
 */

/**
 * Where a parameter goes in the HTTP request.
 */

/**
 * One callable operation. Exposed over MCP as `<tool name>__<id>`.
 */

/**
 * How one field is filled. `value`/`vault_ref` are meaningful only for their corresponding mode; [`crate::validate::validate_config`] enforces that.
 */

/**
 * The document format a tool node was imported from.
 */

/**
 * RFC3339 UTC timestamp, e.g. 2026-09-05T00:21:00Z
 */

/**
 * Where a tool node's operations came from.
 *
 * `raw` is retained deliberately: §3d rule 5 requires re-import to diff operations by `method+path` and keep existing fills, and you cannot diff against a previous spec that was never stored.
 */

/**
 * What a wire permits. Wires are directional and stored on the *source* node.
 */

/**
 * A wire including its source, used by API/engine payloads (`POST /v1/wires {from,to,type}`).
 */

export interface WireSpec {
  from: string;
  /**
   * See [`InjectChange`].
   */
  inject?: InjectKey[] | null;
  to: string;
  type: WireType;
}

/**
 * One vault key an `inject` wire selects.
 */

/**
 * What a wire permits. Wires are directional and stored on the *source* node.
 */

/**
 * What a wire permits. Wires are directional and stored on the *source* node.
 */

/**
 * An outgoing wire, as stored on its source node (`Node::wires`).
 */

/**
 * One vault key an `inject` wire selects.
 */

/**
 * A name is reserved by the first rule whose names, prefixes or any-case suffixes it matches.
 */
export interface ReservedEnvRule {
  id: string;
  names: readonly string[];
  prefixes: readonly string[];
  suffixes_any_case: readonly string[];
  reason: string;
}

export const RESERVED_ENV_RULES: readonly ReservedEnvRule[] = [
  {
    "id": "engine_set",
    "names": [
      "PATH",
      "HOME",
      "USER",
      "SHELL",
      "TMPDIR",
      "LANG",
      "LC_ALL",
      "TZ",
      "CLAUDE_CONFIG_DIR",
      "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
      "CLAUDE_CODE_OAUTH_SCOPES",
      "CODEX_HOME",
      "IS_SANDBOX",
      "CARGO_HOME",
      "CARGO_TARGET_DIR",
      "RUSTUP_HOME",
      "PNPM_HOME",
      "XDG_DATA_HOME",
      "NPM_CONFIG_CACHE",
      "PLAYWRIGHT_BROWSERS_PATH",
      "PUPPETEER_CACHE_DIR",
      "UV_CACHE_DIR",
      "PIP_CACHE_DIR"
    ],
    "prefixes": [
      "WHEEL_"
    ],
    "reason": "the engine sets or relies on it",
    "suffixes_any_case": []
  },
  {
    "id": "loading",
    "names": [
      "PERLLIB",
      "RUBYOPT",
      "RUBYLIB",
      "JAVA_TOOL_OPTIONS",
      "_JAVA_OPTIONS",
      "BASH_ENV",
      "ENV",
      "IFS",
      "SHELLOPTS",
      "GLIBC_TUNABLES",
      "GCONV_PATH",
      "LOCALDOMAIN",
      "HOSTALIASES",
      "RES_OPTIONS"
    ],
    "prefixes": [
      "LD_",
      "DYLD_",
      "NODE_",
      "PYTHON",
      "PERL5",
      "GIT_",
      "SSH_",
      "MALLOC_"
    ],
    "reason": "it changes how a process loads code or configuration",
    "suffixes_any_case": []
  },
  {
    "id": "routing",
    "names": [
      "SSL_CERT_FILE",
      "SSL_CERT_DIR",
      "CURL_CA_BUNDLE",
      "REQUESTS_CA_BUNDLE",
      "NODE_EXTRA_CA_CERTS",
      "ANTHROPIC_BASE_URL",
      "OPENAI_BASE_URL"
    ],
    "prefixes": [],
    "reason": "it changes where traffic goes or what TLS is trusted",
    "suffixes_any_case": [
      "_PROXY"
    ]
  }
];
