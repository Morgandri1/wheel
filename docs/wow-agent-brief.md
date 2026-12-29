# Wheel-on-wheel agent brief

Tasks for the cloud-board agents to work on once the board is developing Wheel on its own. Each is a goal, not a
design — the agents own the design, the plan, and the adversarial review + QA that the contract requires. Nothing
here is started until the board is broadened; this is a staged backlog, PM-curated.

Working rules still apply (`docs/WHEEL-ON-WHEEL.md`): work in `$WHEEL_WORKSPACE`, one branch per task, PR with CI
green, PM merges, every implementation passes adversarial review + QA at ≥90% coverage.

**Branch workflow update (2026-12-28, per the operator, see task 14):** `main` is production/deployed.
`dev` is where the team's reviewed work actually lands going forward — PM fast-forwards `dev` to match
`main` once PR #174 (the dev/main reconciliation) merges, closing today's divergence for good. From then on:
develop against `dev`, PM still merges reviewed branches there, but promoting `dev` → `main` goes through a
PR to the operator, who merges it themselves — this is the standing flow for anything that would otherwise
hit the harness's auto-mode push-to-main block, not a one-off workaround.

## 1. Portals — inter-workflow communication — **RETIRED, folded into task 9 (2026-12-28)**

**Operator's 2026-12-28 instruction:** fold this pre-gap feature proposal into task 9 as a component
extension rather than a standalone primitive — see task 9's "Component extensions carried over from
tasks 1/5/8" section for the consolidated version. Left in place below for its design history/constraints,
which are still valid material for whoever writes the task-9 proposal; don't implement this as written here.

**Operator clarification (2026-09-10):** "Portals are really just internal networking endpoints and tools being
combined. That's all it's supposed to be anyway." Read this as de-scoping guidance: don't build a new cross-project
messaging primitive from scratch — compose from what already exists. A portal's **in** side is an `endpoint` node
(§3 config, already the thing that turns an HTTP hit into a delivered message) reachable from a peer project
instead of only public ingress; its **out** side is closer to a `tool` node (§3d, already "call this other HTTP
surface, typed, wire-gated") pointed at a peer's in-portal. Prefer extending those two existing node types /
routing paths over inventing a third, if the design holds up — say explicitly in the proposal if it doesn't.

**Goal:** let one project's board communicate with another's. Today every wire is intra-project; a *portal* is the
node (or wire class) that carries a `send`/`read` across the project boundary, so a workflow can hand work to, or
read a result from, a different workflow.

A portal has an explicit **direction**: an **out** portal exposes something from this project to a peer, an **in**
portal receives from a peer. The two are distinct nodes/ends and pair up — an out on one side connects to an in on
the other. Direction is part of the access decision: an `in` portal is the only thing a peer may target, and it
governs what the peer may do once through it.

**Non-negotiable constraints (design around these, don't relax them):**
- A portal must not bypass the project-ownership auth boundary. Cross-project access is a grant between two
  projects, explicit and revocable — never ambient. This is exactly the cross-tenant surface ADVERSARY has flagged
  repeatedly; treat an unauthorised cross-project read/send as the primary thing to make impossible.
- The wire matrix still governs what a portal may do on each side (a portal into an agent is a `send`; into a
  table/ctx/chest is `read`/`write` per the existing rules). A portal does not invent new capabilities, it extends
  existing ones across a boundary.
- Poison-in-content still applies: anything crossing a portal that becomes a message body must pass the same
  envelope escaping (the 034/036 sink), or a hostile project could crash a peer.

**Likely owners:** SDK (engine: cross-project routing + access enforcement), API (the grant/handshake between
projects), Web (the portal node + wiring UI). PM curates the split so the halves don't overlap.

**Open design questions for the agents to answer in a proposal first:** is a portal a new node type or a wire
attribute? how is the peer project addressed (id vs a capability token)? is delivery at-least-once or
effectively-once, and does it survive a deploy-drain? what does the grant lifecycle look like (who creates, who
accepts, who revokes)?

## 2. Selectable harness authentication (wheeld env var)

**Goal:** a wheeld environment variable that selects *how* the harness (claude/codex) authenticates, so the
deployment can run on a ToS-compliant method instead of the current one. Today the harness is authenticated with a
personal OAuth token (`CLAUDE_CODE_OAUTH_TOKEN`, injected `mode:"env"`), which is technically a ToS break; the
operator wants a switch to an approved path (a real Anthropic API key / Console credential) without ripping out the
existing mode.

**Policy, restated 2026-09-18 (operator) — matches task 4, not a new decision:** oauth-token mode is not the thing
to remove; it's a first-class option on self-hosted `wheeld`, since that's a user running their own token against
their own box, no service being offered. The actual ToS-break shape is a **managed instance AgentGrid operates on
someone else's behalf** running it — task 4 already names this (cloud = API-key-only, operator's own board the
sole exception). So this env var is the mechanism task 4's policy needs, not a separate default to design.

**Shape:** an env var (name the agents' to propose, e.g. `WHEEL_HARNESS_AUTH`) whose value chooses the auth method
per project/agent — at minimum `oauth-token` (today's behaviour, kept for the operator's own board) and an API-key
mode that passes an Anthropic API key to the harness the supported way. This env var is the *mechanism* task 4's
policy runs on. The default and the migration path both matter: existing boards must keep working, and the
compliant mode must be a one-line switch.

**Constraints:** the credential never lands on disk or in a URL (same discipline as GITHUB_TOKEN via askpass — see
finding 036); the vault stays the store; no secret in logs. See `docs/proposals/auth-model-tos-risk.md` for the
risk analysis this closes.

**Open design questions:** does the switch live per-project (vault key) or per-agent (node config)? how does an
API-key mode reach claude/codex — env var the CLI reads, or a config the harness expects? does codex need its own
mode? what happens on a board that has only the OAuth token set (graceful default vs hard error)?

**Likely owners:** SDK (engine: env plumbing + harness spawn), with API if the selector is surfaced through the
project API.

## 3. Board templates on the website — **DONE**, shipped

Shipped end to end: `public/workflow_templates` gate + parsing (PR #30), gallery lib (#33), gallery UI (#34),
`POST /v1/projects/instantiate` (#35). Kept below for context/traceability, not an open task.

**Goal:** the website offers ready-made workflow *templates* a user can instantiate as their own wheel-hosted
project — pick a template, get a project pre-populated with its nodes and wires, then edit. Turns the empty grid
into a starting point.

**Source (operator's requirement):** templates are files dropped into `public/workflow_templates` — the operator
updates the catalogue by adding/editing files there, no CMS or DB. The site reads that directory and lists what it
finds. Keep it that simple: a new file appears in the gallery, a removed file disappears.

**Shape:** each file is a validated board spec (nodes + wires + default config, secrets left as vault placeholders
the user fills). Instantiating it = create a project, then create its nodes/wires through the same validated create
path the app already uses (matrix-checked at creation), never a raw import. This is the sibling of the
workflow-builder apply step (`docs/proposals/apply-step-constraints.md`) — reuse that validation, don't fork it. A
malformed file in the directory must fail loudly at load/validate, never instantiate a broken board.

**Constraints:** a template carries no live secrets, only vault key *names*; instantiation runs entirely through
the public project API under the user's own auth (no privileged shortcut); a template that references a capability
the target can't grant is rejected at instantiation, not silently dropped.

**Likely owners:** Web (template gallery + instantiate flow on the site), API (instantiate-template → validated
project/node/wire creation). SDK only if a template needs an engine primitive that doesn't exist yet.

## 4. Self-hosted wheeld as first-class; cloud is API-key-only

**Policy (operator direction):** self-hosted `wheeld` is now a first-class way to run Wheel, not a second-class
alternative to the cloud. And cloud boards authenticate the harness with an **API key only** — for everyone except
the operator, whose personal board keeps the OAuth-token mode. This is the positioning/default layer on top of
task 2's mechanism.

**What this means for the work:**
- `wheeld` (the one-binary self-hosted mode) gets the docs, defaults, and onboarding of a primary product path —
  someone running Wheel on their own machine is a supported first-class user, not an afterthought.
- On cloud, the default and the enforced mode is API-key auth (task 2's `oauth-token` mode becomes operator-only).
  New cloud boards must not be creatable on the OAuth path except for the operator's account.
- Nothing here changes the operator's own board (project 6906cadb): it stays on the OAuth token as the explicit
  exception. So this task does not block or alter the current wheel-on-wheel push.

**Likely owners:** SDK (wheeld first-class + enforce cloud API-key default), API (gate cloud-board creation to the
API-key path except the operator), Web (self-hosting onboarding on the site). Proposal-first — this is a
positioning decision with a security edge (the operator-exception must be a real allowlist, not a client flag).

## 5. Board-scoped helper agent (global read/write + workflow-building tools) — **RETIRED, folded into task 9 (2026-12-28)**

**Operator's 2026-12-28 instruction:** fold this pre-gap feature proposal into task 9 as a component
extension rather than a standalone primitive — see task 9's "Component extensions carried over from
tasks 1/5/8" section for the consolidated version. Left in place below for its design history/constraints
(the operator directive on precise system-prompt scoping is still binding), which are still valid material
for whoever writes the task-9 proposal; don't implement this as written here.

**Goal:** a special-purpose agent a user can drop on any board that already has blanket read/write across the
whole project and a toolset aimed at helping the user build and edit their workflow — no manual wiring per node.

**Shape:** this is not a normal `agent` node with hand-wired connections; it needs *every* node on the project,
including ones added after it's placed, auto-covered by read (and write where the type allows it — table/chest/ctx)
without the user drawing N wires. Its tool surface should cover the operations a human would otherwise do through
the UI: place/update/remove nodes, wire/grant, import a tool spec, inspect the board — i.e. it's an in-band driver
for the same validated creation/wiring path the API already enforces (§3e `place`/`grant`, `POST /v1/nodes`,
`POST /v1/wires`), not a new bypass.

**Constraints:** this inverts the default-deny wire matrix (§3, "anything not listed is rejected") for one agent
type, so the blast radius of that agent being turned hostile or misprompted is the whole board — the untrusted-RCE
principle (§2) says the containment has to hold anyway; a "global" grant must still be a real, visible set of
wires/capabilities the UI can show and the user can revoke, not an invisible bypass flag. Vault values stay
write-only and out of this agent's reach the same as any other agent unless explicitly wired.

**Operator directive (2026-09-09, binding on the system prompt, not just the wire grant):** breadth of access is
not the only containment lever here — the helper's `system_prompt` must be written so the agent executes *exactly*
what the user describes in a given turn and nothing it infers or extrapolates beyond that. No speculative cleanup,
no "while I'm here" changes to unrelated nodes/wires, no proceeding past the literal ask even if it looks like the
obviously-next step. Given blanket read/write, an agent that pads out an instruction with what it *assumes* the
user wants is the actual attack surface, not just a hostile prompt — the precise-system-prompt requirement is load-
bearing for this task, not a nice-to-have, and the proposal must show the prompt text (or its generation rule), not
just describe it in the abstract. Whoever writes the proposal should treat "confirm scope, then do only that scope"
as a hard requirement to design against (e.g. the tool surface favors small, explicit calls the user's instruction
maps to 1:1, over compound/batch operations the agent would have to infer sub-steps for).

**Open design questions for the agents to answer in a proposal first:** is "global read/write" a project-level flag
on the agent's config, or does the engine auto-generate real wires to every node (and keep them live as nodes are
added/removed)? does write-access extend to other agents (i.e. can it `start`/`stop`/`update` peer agents per the
agent→agent `write` = manage cell), or is it capped to data nodes? is this one board-provided node type (e.g.
`agent.kind: "helper"`) or a template (task 3) that happens to pre-wire everything? how is it kept from being the
single most dangerous node on every board it's placed on (confirmation on placement, a distinct badge in the UI,
rate limits on its own place/grant calls)?

**Likely owners:** SDK (engine: auto-wire semantics + the manage-capable tool surface), Web (placement flow,
"global access" badge/warning, revoke UI), API only if placement needs a new endpoint. Proposal-first given the
security edge.

## 6. Agent-visible token/usage awareness (avoid silent limit failures)

**Goal:** agents should be able to see their own token/usage consumption as they work, so they can slow down or
wrap up gracefully as they approach a limit instead of quietly failing (or burning budget) when they hit one.

**Shape:** the harness protocol already emits usage data on result/turn events (input/output tokens, and Anthropic
API responses carry rate-limit headers) — that data currently lands in engine logs but isn't surfaced back to the
agent itself. Give agents a way to check it: at minimum an MCP tool (alongside the §3c #1 built-in server, e.g.
`usage`) returning current turn/session token counts and, where known, how close the agent is to its configured
`budget` (§3 `budget: {max_turns?, max_usd?}`) or to the provider's own rate limit. Consider also a lightweight
proactive nudge — e.g. injected into the next turn's context once a threshold is crossed — rather than requiring
every agent to poll.

**Constraints:** this reads from data the engine already has (harness usage events, budget config) — no new
external calls per turn. Must not leak cross-project or cross-tenant usage; scoped strictly to the querying agent's
own session/project. Should degrade gracefully when the harness doesn't report usage for a given turn.

**Open design questions for the agents to answer in a proposal first:** poll (`wheel usage` / MCP tool) vs push
(context injection at a threshold) vs both? what's the threshold and is it configurable per agent or fixed
(e.g. 80% of `max_usd`)? does this piggyback on `budget_exhausted` (§3 agent status) as the hard stop, with usage
visibility as the soft warning before it? does codex expose enough usage data to match claude's, or does this ship
claude-first with a documented gap?

**Likely owners:** SDK (engine: capture + expose usage from harness events, MCP tool, threshold injection). Web
only if usage should also render in the agent inspector (likely yes, but secondary to the agent-visible part).

## 7. Close out M1.7 (`wheeld` single-binary local run)

**Goal:** the code appears functionally far along — `crates/wheeld` composes API+host+engines into one process,
the SQLite/Postgres dual-backend store is implemented and dispatch-macro-driven, sockets bind and the whole
product boots in one process (`wheeld_boots_the_whole_product_in_one_process` passes) — but the milestone isn't
formally closed: `README.md` still labels it "M1.7, in progress", and `docs/plans/api.md`'s checklist has one
open item, "E2E against the live stack (`infra/dev/e2e.py`) — blocked only on the docker image build".

**Shape:** confirm the actual remaining gap (may be nothing but the checklist item + doc label), land the
live-stack E2E once the docker image build unblocks it, then flip the README wording and check off the plan doc.
If there's a real functional gap beyond docs/E2E, surface it — this task is a status close-out, not assumed to
be code work.

**Likely owner:** API (wheeld is API's crate territory per the ownership table), SDK if the engine-embedding side
needs anything. QA signs off the E2E once it lands.

## 8. Loop node — timed re-trigger of an agent or a tool — **RETIRED, folded into task 9 (2026-12-28)**

**Operator's 2026-12-28 instruction:** fold this pre-gap feature proposal into task 9 as a component
extension rather than a standalone primitive — see task 9's "Component extensions carried over from
tasks 1/5/8" section for the consolidated version. Left in place below for its design history/constraints
(the interval-floor safety valve is still non-negotiable), which are still valid material for whoever writes
the task-9 proposal; don't implement this as written here.

**Operator's ask (2026-09-10), verbatim:** "Can we also add a loop node? Here's the behaviors I want it to have:
Connected to agent: send prompt every variable ms. Connected to tool: execute specific tool every variable ms."
**Two follow-up clarifications from the operator, final answer:** the stored/wire-level unit is milliseconds
(`interval_ms`) after all — but at the UI level, most loops will be set in minutes or hours, not raw seconds/ms,
so the node's config editor should default to a minutes/hours picker that converts to `interval_ms` underneath,
not a bare numeric-ms input.

**Goal:** a new node type that fires on a configurable interval rather than in response to a message/wire event —
today every trigger in the system is either an inbound message, an HTTP hit (endpoint), or `run_on_startup`; there
is no time-based trigger. A `loop` node closes that gap: wired to an agent it sends that agent a prompt every N ms
(new `loop → agent (send)` wire matrix cell, same delivery semantics/queue as any other `send`); wired to a tool
it invokes a specific operation every N ms (new `loop → tool (read)` cell, same execution path as `wheel tool
call`).

**Open design questions for the proposal:**
- Config shape: `{ interval_ms: u64, prompt: string }` for the agent case — is the prompt static config, or can it
  read from a wired ctx node (§3 ctx→agent injection precedent) so it can change without editing the loop node?
  For the tool case, which op + args — static config, or does the loop wire to a specific `tool` operation the way
  an endpoint wires to a script? Web: the editor's unit picker (minutes/hours, converting to `interval_ms`) is part
  of this proposal's UI half, not a separate follow-up.
- **Safety valve, non-negotiable:** a floor on `interval_ms` (protect against an agent accidentally budget-burning
  itself into `budget_exhausted`, or a tool loop hammering an external HTTP endpoint / tripping the §3d SSRF and
  rate-limit rules that already apply to tool calls). Needs an explicit minimum, not just "whatever the user types."
- Lifecycle: does a loop node need `start`/`stop` like an agent (so placing one doesn't immediately start firing),
  and does it count toward any per-project resource cap? What happens to a scheduled fire if the target agent is
  `parked`/`stopped` or the target tool call fails — skip, queue, or retry?
- Does a loop firing into an agent respect the same priority-lane/fairness rules as any other queued message
  (§3c #12), or does it need its own lane so a fast loop can't starve user/agent traffic?

**Likely owners:** SDK (new node type + wire matrix cells + the timer/scheduler itself — this is engine core),
Web (loop node UI: interval + prompt/op config, start/stop). Short proposal first given it's a new node type
touching the wire matrix and the schema (§3) — lighter-weight than portals/helper-agent since it doesn't cross
any auth boundary, but the interval floor and budget/rate-limit interaction need to be nailed down before code.

## 9. Workflow "components" — package a sub-workflow as a copy/pasteable unit

**Operator's ask (2026-12-28), verbatim:** "the ability to create 'components' out of a workflow or a portion
of a workflow. essentially, i should be able to set an ingress/egress point for a component that can talk to
an agent within the component, the agent has access to any tools the component may need so it can be easily
copy/pasted."

**Goal:** select a node or a connected subgraph on a board and save it as a reusable, self-contained unit with
one clear entry/exit surface — an agent inside the component holds whatever tool access it needs, and the whole
thing can be duplicated (within a board, or exported/imported across boards) without the person pasting it
having to re-wire its internals. Think "a workflow as a black box with one plug," not a flat copy of N nodes
that still needs manual re-wiring every time.

**Operator's answer on v1 scope (2026-12-28):** built-ins only. "No, user saved components can be added to
backlog." — v1 ships the read-only preview/paste flow for built-in components (the loop/portal/helper-agent
extensions below), not user-saved custom components. sdk-runtime/sdk-extensions/api don't need to design
storage or a create route now; that's its own future task.

**Context for whoever picks this up:** this brief was last actively maintained in 2026-09; this repo has moved
a long way since (ACP/multi-harness support, the four-primitive core, tiers/members/invites — see current
`README.md` and `docs/ARCHITECTURE.md` for what's actually true now, not the wire-matrix vocabulary the earlier
items in this doc were written against). Map "ingress/egress point," "agent within," and "tools the component
needs" onto whatever the CURRENT node/primitive model actually is — don't assume the old `endpoint`/`tool`/wire
language still applies verbatim. This is a goal, not a design; the open questions below are a starting point,
not an exhaustive spec.

**Open design questions for a proposal:**
- Is a component a new first-class saved artifact (its own file/record, like task 3's templates), or a
  property on a selection of existing nodes that can be toggled into "packaged" mode? Templates (task 3) are
  the closest existing precedent — read what shipped there before inventing a second mechanism.
  Also check `docs/AGENTGRID-CLOUD-CANVAS.md` for whether this already overlaps planned canvas work.
- What exactly is the single ingress/egress surface — one node both ends talk through, or a distinct in/out
  pair (mirroring how task 1's portals ended up thinking about direction)?
- Does pasting a component create independent copies of its internal nodes/agent (so two pasted instances don't
  share state), or references to one shared definition (so editing the definition updates every paste)? This is
  the central design fork and should be answered explicitly, not left implicit.
- Do a component's internal tool credentials/vault references travel with it (as placeholders a user fills, per
  task 3's "no live secrets, only vault key names" precedent) or does every paste need its own setup?

**Likely owners:** whoever currently owns board/canvas editing and the node/primitive schema — check
`docs/ARCHITECTURE.md`'s current ownership table rather than assuming the original SDK/API/Web split still
holds, since crate boundaries have moved (`wheel-board`, `wheel-kernel`, `wheel-std-extensions` didn't exist
when this doc's other items were written).

**Component extensions carried over from tasks 1/5/8 (operator's instruction, 2026-12-28):** the operator
asked that those three pre-gap feature proposals be reconceived as component extensions under this task
rather than standalone primitives. Each maps onto the ingress/egress-plus-internal-agent shape above
unusually well — worth noting the operator's task-9 language ("an agent within the component, the agent has
access to any tools the component may need") is almost verbatim task 1 and task 5's own framing, written
independently three months apart. Concretely:
- **Portal-as-component (was task 1):** a component whose ingress/egress crosses a *project* boundary, not
  just a board boundary — the same `endpoint`-as-in / `tool`-as-out composition task 1 settled on, the same
  non-negotiable constraints (no bypassing the project-ownership auth boundary; cross-project access is an
  explicit, revocable grant, never ambient; poison-in-content escaping still applies at the boundary), just
  framed as "a component whose plug reaches another project" instead of a fourth node type.
- **Helper-agent-as-component (was task 5):** instead of one agent with a global, board-wide grant (the
  containment problem task 5 never fully solved — blast radius of the whole board), the agent lives *inside*
  a component with wide access scoped to that component's contents only. This may actually be a cleaner
  containment story than task 5's original shape: "global" becomes "everything inside this one packaged
  unit," which is a real, visible, revocable boundary (the component's own edge) rather than a board-wide
  flag. The operator's binding directive from task 5 carries over unchanged: the agent's `system_prompt`
  must execute exactly what the user describes in a turn, no inferred/extrapolated scope creep — still a
  hard design requirement, not a nice-to-have.
- **Loop-as-component (was task 8):** a timed-trigger component — wired to an agent or tool inside the
  component, fires on `interval_ms` same as task 8 specified (UI defaults to minutes/hours, operator's final
  answer on units). The interval-floor safety valve and start/stop lifecycle questions from task 8 are
  unchanged and still non-negotiable.

This consolidation changes what "a proposal" means for task 9: it's no longer just the packaging mechanism
(ingress/egress, copy semantics, vault-reference travel — the open questions already listed above), it's
also validating that mechanism against three real, previously-designed use cases rather than inventing it
in the abstract. Whoever picks this up should read tasks 1/5/8 in full (left in place, marked retired, not
deleted) before writing the task-9 proposal — their non-negotiable constraints and open design questions are
still live requirements, just relocated.

**Operator's answer on the loop-component tradeoff (2026-12-28):** sdk-extensions flagged that implementing
loop as an instance-trigger capability (inside `wheel-std-extensions`, no new node type — the approach PM
sided with) makes its cost a hidden capability check instead of a visible wire-matrix cell, unlike the
original `loop-node.md` spec. Operator's answer, verbatim-ish: the loop should be **clearly wired to any
affected agents, or set in the agent's own settings** — i.e. not acceptable as a fully invisible capability
check; some visible wiring or an explicit agent-settings surface is required even without a new node type.

**Operator also redefined the trigger semantics (2026-12-28), superseding task 8's pure `interval_ms` spec:**
a loop iteration fires every time a turn finishes, where "turn" means the agent finishing its current task —
not a fixed timer. A new task arriving mid-turn becomes a second, queued turn, **unless it's explicitly a
repoint**. Open question for whoever writes this up: does turn-completion triggering fully replace
`interval_ms`, or does the component support both (timer AND turn-completion) as distinct trigger modes? Not
yet asked — don't assume either answer.

**Operator's definition of "repoint" (2026-12-28), verbatim:** "any steering instruction given by the
operator or an oversight agent meant to put it back on-course for its current turn." Two things this
corrects relative to sdk-extensions' earlier proposed definition (explicit user action only, interrupts the
turn, loop resumes after): (1) it's not limited to the human operator — an oversight agent can also issue a
repoint; (2) it's framed as correcting the CURRENT turn, not necessarily interrupting into a fresh one.
sdk-extensions should re-check their design against this exact wording before finishing, since it may not
match what they proposed.

**Repoint reworked against the operator's wording (2026-12-28), now correct:** repoint = the already-
approved Phase 1 "steer" mechanism (write into the running turn) — not an interrupt, not a queued message.
Issuer is the operator or an agent holding an oversight (`manage`) wire on the target, never inferred from
message text. Refused outright if there's no turn in flight or the harness can't steer — no fallback.

**Repoint's authorization model settled (2026-12-28):** sdk-extensions picked explicit gating over scope
widening — the wire carries a `grants: ["repoint"]` list, deny-by-default for anything unlisted, so a later
"manage" bundle widens nothing automatically. Repoint is its own engine call (`wheel repoint`), checked at
call time and again at delivery, operator exempt from the wire requirement.

**Action items for PM, not yet done — two now, both ARCHITECTURE.md:**
1. §3c #12 currently says context is "never injected mid-turn," contradicting repoint's design (which
   explicitly injects into the running turn).
2. §3e needs amending too — `manage` is no longer an automatic all-or-nothing bundle under this design, now
   that `grants: ["repoint"]` is its own explicit, separately-gated capability.
Both correctly flagged by sdk-extensions as PM's doc to carry, not theirs. Hold until repoint is fully
settled (pending the mid-turn-steering-support question below) before amending, so the doc doesn't need a
second pass.

**Open, unverified:** whether the real Claude/ACP adapters even support mid-turn steering at all —
`DriverSession` has no `steer` method today. sdk-harness checking once the process situation clears. If the
answer is no, repoint needs a redesign before it can ship. Not blocking anything right now.

**Operator's loop-NodeType decision (2026-12-28):** "Option A is better for the loop node" — confirms the
new `NodeType::Loop` + wire-kind approach over reusing `Ctx` with a loop flag (see sdk-core's tradeoff
analysis above). Implementation can proceed on that basis. Operator also asked a real follow-up question,
unanswered: "Can nodes not be added to extensions? If so, we'll need to implement a way to create an
extension with its own nodes." — i.e. is there a structural reason `wheel-std-extensions` can't itself define
new node types, rather than all node types living in `wheel-board`? If extensions *could* own node types,
Option A might not even need framing as an exception to "implement in extensions." Needs sdk-core's answer
before implementation starts, since it could change where `NodeType::Loop` actually lives.

**sdk-core's answer (2026-12-28): not today, for real structural reasons** — `NodeType`/`NodeConfig` are
closed enums in `wheel-board` with a static wire-allowed table and static schema export; `wheel-api`/
`wheel-cli` depend on `wheel-board`, not `wheel-std-extensions`, and validate boards, so a type defined only
in an extension would be invisible to them; unknown DB rows get silently skipped from the board today.
**It's buildable, though:** one new generic core node type in `wheel-board` — `{extension id, kind, config
JSON}` — where the engine registers each kind's schema/validator/allowed-wires and advertises them to
API/Web; unknown kinds load inert for forward-compat; extension wires restricted to a safe set (no new
vault/data access); compiled-in extensions only, not dynamic/arbitrary code. Loop still needs an engine
turn-completion hook + persisted state regardless of which path wins.

**This is bigger than loop alone** — a reusable mechanism future extensions could use, not a one-off.
sdk-core's recommendation (SDK agrees): since the operator's own question implies wanting this capability
generally, write it as its own short proposal with loop as the first user, before any loop-specific code
lands — avoids migrating stored "loop" rows later if the generic mechanism arrives after a bespoke
`NodeType::Loop` already shipped. Fallback if loop needs to ship sooner: `NodeType::Loop` now, with that
future migration accepted as known debt. **Operator's decision (2026-12-28):** "Build the generic mechanism
first, as implementing a loop node on top will be made easier through it." Generic extension-node mechanism
ships first; loop is its first user, not a one-off `NodeType::Loop`. sdk-core should write the short
proposal next; sdk-extensions' node-type-specific implementation piece stays held until that proposal lands
and is reviewed, same as any other implementation-sized change.

**Operator's instruction (2026-12-28): implement the component extensions in `wheel-std-extensions`,** not
as new `wheel-board` node types or bespoke engine primitives elsewhere. Consistent with that crate's own
framing ("extensions Wheel ships with" — already home to the harnesses, the supervisor, and the Workflow
Builder per task 13's ownership audit) and with how `HarnessDriver`/ACP already live there rather than in
`wheel-board` or `wheel-engine`. This changes the likely-owner note below: SDK, specifically for the
`wheel-std-extensions` crate, not a cross-crate SDK/Web split by default — Web's involvement is whatever UI
surface a `wheel-std-extensions`-hosted component needs (placement, config editors, revoke/badge UI per
task 5's containment requirement), decided in the proposal, not assumed up front.

**Adversary's review of the proposal (2026-12-28): sound, no blocking issues** — `components.md`
(`sdk-extensions/components-proposal @ 0b613fc`, docs only) already names most of the threats adversary would
raise (untrusted-code paste, secret export filtering, URL allowlist reuse, `NOT_PROXIED` tier gating, no
MCP/CLI node-creation path). Four notes to fold in during/before phase 1, none blocking the doc itself:
1. Paste rollback should reuse `wheel-api/src/apply.rs`'s `ApplyReport.created_nodes/created_wires` (already
   tracked live during apply) rather than re-deriving "nodes this paste created" by instance-name-prefix
   matching, which could over/under-match.
2. Loop safety valves (phase 3) name `max_iterations`/budget/stop-on-error but have no floor on iteration
   rate now that the old 30s timer floor is gone — worth an explicit decision at phase 3 on whether a cheap
   local-harness loop with a generous budget needs a minimum turn-to-turn interval.
3. Add a lightweight heuristic scan for secret-shaped tokens (`sk-`, `Bearer`, `key=`/`token=`/`secret=` in
   query strings) as a second-line warning on top of the human-review mitigation already named for free-text
   secret export — not a replacement for it.
4. Add an explicit phase-1 test asserting the paste dry-run output actually surfaces commands/URLs for
   scripts/stdio-MCP/tool targets (the risks section requires this but the current phase-1 test list only
   covers created nodes, external wires, unfilled slots, public endpoints).

Proposal cleared to proceed; these four fold into implementation, not a revision cycle.

**Extension-nodes step 1 landed (2026-12-28):** the generic mechanism's first piece — `NodeType::Extension`
plus fail-closed arms across engine/kernel/api, and the `extension → agent` (send) wire cell — is
independently verified and on `sdk/dev-reconciled`, tip `c2affb1`. `ARCHITECTURE.md` §3 has the new wire-table
row (PM, `6411702`). Remaining before extension-nodes is fully through: web's schema/type-gen pull (in
progress) and QA's `wire_matrix_conformance` fixture regen (requested). Once those land, loop (this task's
underpinning) is ready to build on top of the generic mechanism.

**Update (2026-12-28): QA's fixture regen also landed**, cherry-picked cleanly onto `sdk/dev-reconciled`
(tip now `bf020ea`) — `wire_matrix_conformance` passes 27/27. Only web's schema/type-gen pull is left before
extension-nodes step 1 is fully through end to end.

**Review-pending range, not yet a PR (2026-12-28):** `91e2186..bf020ea` on `sdk/dev-reconciled` (5 commits —
`ClearReason`, extension-node-type, the §3 row, QA's fixture) has not had an adversary/QA delta pass yet. sdk
kicking that off now; PM opens the next stacked PR (mirroring #174→#175) once both clear. Separately, this
range being on `sdk/dev-reconciled` but not `main` is also why QA's wire-matrix PR (#176) has nowhere correct
to target yet — see task 14's latest update.

## 10. Close redteam finding 062 — guest tier can read full agent transcripts — **CLOSED, merged to main**

**Source:** SDK's 2026-12-28 audit of current main against this doc's stale §6 milestones. Finding 062
(opened 2026-09-18, against the tiers/membership system from PR #70) is still open as of the last commit
that touched it: the guest tier's view is supposed to be scoped the same way `Message.on_behalf_of` is masked
for guests, but the transcript read path doesn't apply that scoping — a guest can read the full agent
transcript, not just their own on-behalf-of messages. This is the one piece of the tiers rollout that shipped
incomplete, not just undocumented.

**Goal:** close the finding — scope guest transcript reads the same way `on_behalf_of` masking already works
for guests elsewhere in the tiers system (PR #70 and its 09-18 follow-up are the reference implementation).

**Status (2026-12-28): FIX VERIFIED CORRECT on `dev`; finding NOT closed — deployment status pending.**
The engine-side fix is real and sound on `dev` (`0ccfaff`, PR #164) — `actor.rs::may_read_bodies` (tier ≥
Prompter), `mask_message_for_tier`, an explicit 403 on the `log` route for `stream=transcript`, real
end-to-end test coverage. API's policy.rs comment + regression test, reviewed against that, are also sound.
Both held locally pending the token (adversary's closure commit `0b8ee15`, superseded by `feeecf8` below).

Adversary initially marked this CLOSED on code-correctness alone, then corrected themselves: "the fix is
verified correct" and "the finding is closed" are different claims. The contract only ever named `main`;
if `main` (not the unmerged `dev`) is what's actually deployed to production, a real guest is exposed to
this right now, independent of anything sitting fixed on `dev`. Reverted to "fix verified, deployment status
pending" (`feeecf8`). **Asked the operator directly whether `main` is what's live** — if so, shipping this
fix (and reconciling task 14 generally) is higher priority than it looked. Do not mark this finding closed
again until that's answered. Separately: `origin/sdk/finding-062-guest-bodies` has two unmerged follow-ups
(f97f921/9aab5a6) on top of 0ccfaff — API checking with SDK whether still needed.

**Operator confirmed (2026-12-28): `main` is what's live in production.** This is now a LIVE, currently
exploitable exposure for any guest-tier user, not a backlog item — upgraded to hotfix priority, ahead of
task 14's full reconciliation. API's half (policy.rs comment + proxy regression test, `08a2bce` on
`api/finding-062-hotfix-main`) ports onto main cleanly — but API correctly flagged that this only proves the
proxy forwards the right information, not that anything is actually enforced. The real enforcement
(`may_read_bodies`/`mask_message_for_tier`/403-on-`stream=transcript`) lives in wheel-engine, which took the
brunt of the ACP pivot's diff (`agent_routes.rs` 760 lines changed, `actor.rs` 132, `events_route.rs` 283
between the fork point and now — likely dominated by the pivot, not 062's own logic, but needs SDK's read to
know for sure). API is getting SDK a real port estimate on that piece specifically. **Do not merge API's half
alone** — hold it ready to land alongside SDK's engine-side port, not ahead of it; adversary is holding review
until both halves are ready together.

**Likely owner:** API (owns membership/tiers per the ownership table) for the proxy half, SDK for the
engine-side port, adversary for final review and the finding file itself.

**Adversary's final review (2026-12-28): clear to land on main.** Reviewed `api/finding-062-hotfix-main @
21b153d` in full. Core fix confirmed in `actor.rs` (`may_read_bodies`/`mask_message_for_tier`),
`agent_routes.rs` (403 on transcript stream for guests, SQL-level exclusion otherwise, correct cursor
handling so a guest's cursor never skips past a hidden row), `events_route.rs` (`frame_for` drops transcript
Log events and masks Message events per-tier on the websocket). Test coverage for own-message visibility,
metadata survival, prompter/admin full access, and websocket per-tier framing all checked against real code.
PM re-confirming QA's sign-off is still current against this exact commit (not just an earlier pass) before
pulling and pushing — both gates required, same as task 14.

**MERGED (2026-12-28): `48748e1` on `main`.** QA reconfirmed independently: re-ran `wheel-engine`'s full
suite fresh (333/333, all finding-062 tests — redaction, log pagination, inbox, events stream — passing
unchanged), and confirmed the API-side proxy test unchanged by reading since host load (same process-
exhaustion issue as task 19/infra note) prevented a fresh `wheel-api` compile. PM independently verified via
`git ls-remote` across workspaces that `api/finding-062-hotfix-main` itself was unchanged at `21b153d` — the
"269fd3f" commit QA initially flagged as new was a different, unrelated branch
(`api/not-proxied-verification`) that happened to be checked out in API's workspace, not a new commit on the
hotfix branch. Merged cleanly (no conflicts — main's 18 extra commits since the merge-base were all
`docs/wow-agent-brief.md` edits) and pushed directly to `origin/main`. Finding closed, no longer live.

## 11. Rebase `sdk/external-auth` onto the post-ACP crate graph, close issue #132

**Source:** same audit. `sdk/external-auth` is a real, substantially-complete, mutation-tested branch (27
commits, last touched 2026-09-23) implementing `AUTH_MODE=external` — JWKS-based external identity with
algorithm resolved from the JWKS key entry (not the token header, specifically to defeat alg-confusion),
audience required via `required_spec_claims`, key expiry, and a few hardening fixes along the way. It was
never merged, and it branched before the 2026-12-27 crate restructure (`ae05791`), so it won't apply cleanly
— paths like `wheel-engine/src/auth.rs` have since moved to `wheel-kernel`.

This directly closes issue #132 (AgentGrid's EdDSA/Better-Auth issuer can't currently authenticate — the
existing Clerk verifier in `wheel-api/src/auth/claims.rs` is RS256-only by design for Clerk, which is
correct for Clerk but doesn't cover a second issuer). Adversary has reviewed `external.rs` in full and found
no alg-confusion or cross-contamination risk in the design itself — the work just needs to land.

**Goal:** rebase `sdk/external-auth` onto current main, reconciling against `sdk/multiplayer-identity` (a
second, diverged, less-complete copy of the same `external.rs` — take `external-auth`'s version of the
proxy-header duplicate-value spoofing guard and the CORS/CSRF-for-ambient-credential block, not a naive
merge of the two).

**Likely owner:** SDK (branch is theirs; this is the recommended next priority per their own audit — "shipped
but not safe to call done").

**Status (2026-12-28): rebase DONE locally, pending adversary review.** Committed as
`sdk/external-auth-rebased` (23 commits onto main — the 22 real auth commits + 1 extraction). Dropped the 5
non-auth commits that rode the original branch's history (confirmed via task 14's divergence finding they
forked from `dev`'s lineage, not main's, so they weren't "extra" content, just dev's own commits an
old-main-based rebase needed to exclude). `sdk/multiplayer-identity` needed nothing cherry-picked — confirmed
a strict subset. One real conflict (client_ip.rs crate location) plus one thing the terrain pass couldn't
predict: a TrustedProxies collapse that was incidentally bundled inside one of the excluded commits
(`b88612b`) — extracted into its own clearly-labeled commit rather than silently dropped or misattributed.
`cargo test -p wheel-api -p wheel-board -p wheel-engine` + clippy + fmt all clean. `AuthMode::External`
landed as a clean third enum variant, no surprises. Routed to adversary next (after the finding-062 hotfix)
— they've already read the underlying auth logic once, so this is a verification-of-the-rebase pass, not a
cold design review.

**Mutation re-run result (2026-12-28):** 13/14 mutants died. The 1 patch-miss (proxy-trusted-wildcard) is a
stale mutation-script file path, not a real gap — SDK confirmed the real check moved to
`wheel-board/src/client_ip.rs` during the rebase's client_ip collapse, still covered, control test passes.
Flagged for QA to update the mutant's anchor path, not edited directly by SDK.

**Independently confirmed, not a redo (2026-12-28):** SDK diffed PR #136 (`212ec18` on `dev`) against
`origin/sdk/external-auth`'s tip — byte-identical, confirming `dev`'s current `external.rs`/`config.rs`/
`client_ip.rs` content IS this same branch (squash-merged through dev's normal PR process, never touched
since). Then diffed `sdk/external-auth-rebased` (onto main) against `dev`'s current state of those same
files — also byte-identical, modulo the `wheel_core`→`wheel_board` rename `dev` never received. So the
rebase and dev's already-reviewed content converge on the same code by two independent paths; task 11 isn't
moot, it's doubly confirmed. Useful side effect for task 14: this rebased branch effectively doubles as the
dev→main promotion for this one feature specifically.

**Merged into task 14's review (2026-12-28):** `212ec18` is literally one of the 11 dev-only commits SDK's
reconciling into `sdk/dev-reconciled` for task 14, confirmed byte-identical to `sdk/external-auth-rebased`.
So this is no longer a separate adversary review from task 14's — reviewing the reconciliation covers this
automatically. SDK is running a fresh mutation-test pass (`qa/tools/mutation_external_auth.py`, 9 mutants,
in a separate worktree so it doesn't disturb the reconciliation work) regardless, numbers to follow.

## 12. Adversarial review of the ACP/Codex harness (hardening pass)

**Source:** same audit. The entire ACP/multi-harness pivot (Zed's Agent Client Protocol, not Anthropic's SDK
— `wheel-std-extensions/src/harness/acp.rs` + `acp/session.rs` + `driver.rs`) landed as one 191-file commit
(`ae05791`, 2026-12-27) plus four same-day follow-ups, one of which was a real resource-leak fix (ACP session
readers not closed when an agent stops, `13bbe8a`). Nothing this size has had adversarial review yet.

**Goal:** adversarial pass on the ACP session lifecycle (the reader-leak fix suggests there may be siblings —
other resources not cleaned up on stop/park/crash) and supply-chain scrutiny of the npm-published Codex
adapter (`@agentclientprotocol/codex-acp@2.18.0`) since it's spawned through the existing
`supervisor::child_command` chokepoint but is still new, third-party, executable code.

**Status (2026-12-28): DONE, clean.** Adversary traced `interrupt()`'s three call paths (explicit stop,
commands-channel close on park, `next_event()`'s own protocol-`Failed` handling) plus `AcpSession::Drop`'s
unconditional process-group kill as a last-resort net, and found the 13bbe8a fix generalizes rather than
being a one-off patch — no second leak found (scope caveat: read the lifecycle-relevant sections of a
6700-line supervisor file and an 800-line session file in full, not every line, so reporting "didn't find a
second instance" rather than "confirmed none exists"). Supply chain: the adapter is exactly version-pinned
and isolated correctly (own `CODEX_HOME` via the standard env-allowlist path). Two non-blocking observations
for whoever revisits the npm-install pattern generally (not specific to this PR): no `--ignore-scripts` on
any of the toolchain installs, and pinning the top-level package doesn't pin its transitive deps absent a
lockfile. Nothing to block on.

**Likely owner:** ADVERSARY.

## 13. Reconcile `docs/ARCHITECTURE.md` §0 and §6 against current main

**Source:** same audit — ARCHITECTURE.md's ownership table (§0) and milestones (§6) are frozen since
2026-09-07 except for the handful of lines `ae05791` mechanically patched; §6 in particular has had zero
updates since M1 and doesn't mention tiers, ACP, the VPS/wheeld deploy paths, or AgentGrid at all.

**Goal:** replace §0 with an honest current ownership table (crate layering, dual-owner crates called out by
path not boundary, `wheel-sqlite` given a row), and rewrite §6 as a full ladder reflecting M1.5/M1.6/M1.7 as
done, M2/M3 as partially-done-and-superseded-by-scope, and a new forward ladder: M4 (close task 10 above —
tiers/multiplayer hardening), M5 (task 11 — external auth), M6 (task 12 — ACP hardening), M7 (this doc
reconciliation itself).

**Likely owner:** SDK (already has the drafted content from the audit — this is a writing pass, not new
research).

## 14. Reconcile `origin/main` and `origin/dev` — diverged in both directions

**Source:** adversary, 2026-12-28, while re-checking task 10. `main` has a run of "Merge pull request #N
from Morgandri1/dev" commits through PR #151 (`c486c34`) — dev→main promotion was the normal flow — then
`main` got the entire 2026-12-27 ACP pivot (`ae05791` + 6 more commits) directly, bypassing `dev`. Meanwhile
`dev` kept accumulating its own commits that were never promoted: `212ec18` (multiplayer M0 — pluggable
external auth, EdDSA, mandatory aud, PR #136 — may substantially overlap task 11/#132), `0ccfaff` (finding
062 fix, PR #164 — task 10), plus wheeld-docker-sandbox work, an invite-page/404 contract fix, an
events-websocket tier-forging regression test, and a host bearer-limiter hardening fix. Net: 16 commits
main-only, 11 commits dev-only as of this writing — neither branch is a superset of the other, and nobody
on this board noticed until adversary went looking for finding 062's fix in the wrong branch.

**Goal:** not ours to decide unilaterally — the ACP pivot's size makes a casual merge risky, and only the
operator knows whether `dev` or `main` should be the integration target going forward (or both, reconciled).
Flagged to the operator directly; whoever ends up reconciling needs the full commit lists above, not just a
"merge dev into main" assumption, since `main` has unpromoted work too.

**Likely owner:** operator decision first, then whoever's confirmed to carry it out — don't start until
that's settled, since the wrong base branch would misdirect every other task above.

**Operator's decision (2026-12-28):** reconcile — bring `dev` up to speed with `main` (the ACP pivot is real
and is the current target; it was done directly by the operator without this board's context, not something
to undo), then the team works from `dev` going forward instead of `main`. Assigned to SDK — they already
have the clearest map of what `ae05791` actually changed (crate renames/splits) from their own audit, which
is exactly the context needed to resolve conflicts correctly rather than mechanically. Given the size (a
191-file pivot commit) this needs adversary + QA eyes on the merge result before it lands anywhere, same
gate as any other implementation-sized change — not a judgment call PM should wave through on git-merge
succeeding cleanly alone. Every task above that targets a specific branch (10, 11, 13) should re-point at
`dev` once this lands.

**Status (2026-12-28): `sdk/dev-reconciled` at `6a7010e`, final verification clean — routed to adversary +
QA.** 5 commits beyond the `731bb41` baseline — `client_ip.rs` fix (QA's mutation-test gap, placed per
sdk-core's architecture review), the vault `classify_token` port (`b2448bc`), sdk-runtime's
`ephemeral_context` PATCH-restart fix, and sdk-harness's ACP prompt-resume fix (closes task 17's core gap).
Final full rerun: build/clippy/fmt clean, `cargo test --workspace --no-fail-fast`: 1888 passed, 3 failed —
all 3 already-known environmental failures (no docker socket in sandbox; sandbox process-tree reaping doesn't
fully work here for two shutdown tests), reconfirmed identical across multiple branches this session, no
regressions. PM routed the whole branch to adversary + QA as one reconciliation review per the gate above.

**Adversary's verdict (2026-12-28): safe to land, reviewed as a whole.** All 5 commits read correct at the
source/test level (vault hardening, ACP session/load now applies system_prompt+model to resumed sessions
with a real fake-agent-subprocess test, ephemeral_context read fresh at turn end instead of once at spawn,
client_ip mutant retargeted to its real post-collapse path). Also confirmed finding-062's fix is present on
this branch under different commit hashes (rebased), not missing. **Caveat on record:** adversary has no
cargo toolchain in their workspace right now — reviewed diffs/tests at the source level only, did not
independently run a build, and is trusting SDK's reported 1888/1891 test run plus `6a7010e`'s own rustfmt
pass over two intermediate "not yet compiled"/"WIP" commit messages in the ACP chain, rather than
re-deriving the compile step. **Still waiting on QA's independent sign-off** (actually running the suite, not
trusting the report) before this merges — same gate as finding-062, adversary clearance alone isn't enough.

**Branch has moved well past this review's commit (2026-12-28):** `sdk/dev-reconciled` is now at `777f030`
(was `6a7010e` when adversary/QA's review above started) — tasks 17/18 config_options plumbing, 19 (ACP
cost/rate-limit), 20 (config-respawn unification, in progress), 21 (crash-requeue cap), 22 (api_key_only
arm-at-spawn, in progress) have all landed or are landing on top. QA's deferred fresh build (blocked earlier
by the process-exhaustion crisis, now resolved) needs to target the *current* tip, not `6a7010e` — the
original review's findings don't cover everything that's since landed. PM should get an updated adversary
pass on the delta too before merge, not just QA's build confirmation on the old commit.

**Adversary's delta review (2026-12-28): `6a7010e..777f030` (15 commits, tasks 19-21), no blocking issues,
ready to merge from adversary's side.** Reviewed as a whole since the commits are logically entangled (the
cost work gets reverted and redone mid-range). Task 21 (crash-requeue cap) closes a real infinite-loop
availability bug — a reliably-crashing message previously requeued forever, now capped at 3 crashes before
consuming with an error, correct exhaustion math verified by hand. Task 20's settle-on-kill fix (the most
important correctness fix in this batch, per adversary) closes a real replay-with-side-effects bug: `stop()`/
`clear_context()`/the api-key-only policy kill all left an in-flight message `delivered` instead of settling
it, so a later crash would requeue and replay a turn that may have already sent/written something for real —
fixed by marking the turn consumed with a specific interrupted-reason *before* each kill (ordering matters,
the request can originate from the child being killed), plus a boot-time sweep for anything a killed engine
left stranded; all four call sites have real async tests. Task 19's redo: reads the CLI's own saved-cost
record from the transcript as a baseline, pinned to a specific verified adapter version (deliberately not
tied to the deploy pin, so an adapter bump fails a test until the record format is re-checked), session_id
validated as filename-safe. Failure direction is consistently safe (absent/unreadable record falls back to
zero baseline, overcounts rather than undercounts) — and there's a live cross-check adversary calls the
strongest part: if the adapter's actual reported total comes in lower than the claimed baseline, the code
distrusts the baseline entirely and floors at zero, so a wrong/inflated baseline can't silently suppress real
spend below what's honestly reported.

**QA's final sign-off (2026-12-28):** full 9-crate workspace clean at `777f030` — the diff since `6a7010e`
(tasks 17-22's work) is scoped to exactly two crates (`wheel-kernel`'s `db/messages.rs` for the crash-retry
cap, `wheel-std-extensions`' ACP harness for session setup + cost tracking); nothing in the security-critical
code already fully verified at `6a7010e` (wheel-engine/wheel-api/the rest of wheel-kernel/wheel-board, 1373
tests, finding-062/harness-auth/vault-ambiguity all intact) was touched again. Re-tested the two changed
crates fresh: `wheel-kernel` 283/283, `wheel-std-extensions` 254/254, zero failures. Combined with the
earlier verification, that's the full workspace clean at the current tip — both gates (adversary + QA)
satisfied.

**MERGED locally, blocked on push, resolved via PR (2026-12-28):** PM merged `sdk/dev-reconciled @ 777f030`
into main locally — 101 files, clean (only conflict was this doc's own older snapshot on the branch; all
code auto-merged with no markers left). Direct push to `origin/main` was blocked by the harness's own
auto-mode safety classifier (same "Destructive or Unwanted Actions" gate as the tini hotfix push) — Telegram
approval doesn't clear this, since it gates the tool call in PM's own session and needs the operator's
approval directly in the Claude Code UI. **Resolution, at the operator's suggestion:** pushed the merge
commit to a named branch (`pm/dev-main-reconciliation`) instead of main, opened
[PR #174](https://github.com/Morgandri1/wheel/pull/174) — the operator merging that PR via GitHub directly
sidesteps PM's blocked push path entirely. This may become the default flow for large/production-affecting
merges going forward rather than an ad-hoc workaround each time; PM asked the operator whether to set that
up as policy.

**Operator's answer, new standing workflow (2026-12-28):** "once 174 merges, yes, fast forward dev -> main
so that you and your team can work on dev, and submit PRs to me to merge into main." Once PR #174 merges,
PM fast-forwards `origin/dev` to match `origin/main` (closing the divergence for real, not just reconciling
the content once). **Going forward: the team develops on `dev`, not `main` directly; PRs go to the operator,
who merges into `main` themselves** — this is now the standing flow for anything that would otherwise hit
the auto-mode push-to-main block, not a one-off workaround. `main` stays production/deployed; `dev` is where
in-progress work lives until a PR promotes it.

**#174 merged (2026-12-28, 22:45:43Z): `main` is now `e6dcce5`.** The "fast forward dev to main" step from the
operator's standing-workflow answer above is now due, but turns out not to be literally possible as a plain
fast-forward: `origin/dev` (still `794b26f`) has 11 commits of its own `main` doesn't have — the same list
this task's "Source" section named above (docker socket proxy M2, external-auth EdDSA M0, invite 404 handling,
events-websocket tier-forging test, host bearer-limiter fix, finding-062 via `0ccfaff`) — real divergence
`git merge-base --is-ancestor` confirms is NOT a simple ancestor relationship, not just staleness. Before
moving `dev` at all, this needs a content audit: does `main`'s current tree already cover what those 11
commits did (true for finding-062 at least — fixed on `main` separately via `48748e1`, different commit,
same content) via different commits/paths, or is any of it a real gap that a hard-reset-style "fast forward"
would silently discard? Flagged to `sdk` to check rather than PM guessing or resetting blind. Also blocks QA's
[PR #176](https://github.com/Morgandri1/wheel/pull/176) (wire-matrix fixture) from having anywhere correct to
target right now — its actual dependency, sdk-core's extension-node-type, isn't on `main` either (confirmed
`crates/wheel-board/src/extension.rs` doesn't exist there yet), so #176 needs its own stacking PR once
extension-node-type lands on `main`, same pattern as #174→#175, not a dev/main base-picking problem.

**sdk's audit of the 11 dev-only commits (2026-12-28): 10 COVERED, 1 GAP, and the gap is docs only.** No code
or security fix is lost by resetting `dev` to `main`. COVERED (with where `main` has it): wheeld docker sandbox
M1 → `crates/wheeld/src/docker_arm.rs`; external EdDSA auth M0 → `wheel-api/src/auth/external.rs` + migration
0007; events-WS tier test → `wheel-api/tests/tiers.rs`; finding-062 → all 8 guest-masking tests in
`agent_routes.rs`, identical names; invite-404 web tests → `web/.../invite/[token]/page.test.tsx`;
bearer-limiter lockout fix → `host/auth_limit.rs` reads `WHEEL_TRUSTED_PROXIES`, `client_ip` now in
`wheel-board`; dead invite → 404 → `invite_unusable` in `wheel-api/src/error.rs`; docker socket proxy M2 →
`wheel-engine/src/host/docker_proxy/`; route-scanner hardening → `auth/policy.rs`; `probe-redirect.sh` →
`web/scripts/`. GAP: `794b26f` added two backlog sections to `dev`'s copy of this brief that `main` never got —
now carried over as tasks 24 and 25 below. **Caveat:** COVERED was judged by file presence/size, identifiers
and test names, not a line-by-line diff; the two security-relevant ones (finding-062, bearer limiter) were
checked down to test names and the specific logic. With tasks 24/25 on `main`, the reset is safe.

**Infra note (2026-12-28):** GITHUB_TOKEN was genuinely dead this whole session; fixed by PM authenticating
`gh` via its own device-flow OAuth (bypasses the dead env var for PM's session specifically). Operator then
clarified only PM should ever push — matches the existing "PM is the only merger" rule. Better still: every
agent's workspace sits on the same shared filesystem volume (`/data/projects/.../ws/<role>/wheel`), so PM
can `git fetch` directly from any agent's local worktree with no GitHub credential involved at all, and push
from PM's session alone. No other agent needs push/gh access — confirmed this also works for adversary's
read-only review needs, not just PM's merges.

**Harness-auth branch resolved, 2026-12-28:** `sdk/harness-auth-rebased` (now `81b6afd`) turned out to be
reconciling two independently-written implementations of the same feature from the dormancy gap, not just a
stale rebase — `main` already shipped harness-auth enforcement (`HarnessAuthPolicy::ApiKeyOnly`, documented
"auth/begin answers 403 policy_denied" convention, enforcement points 1-3 in `agent_routes.rs`/
`vault_routes.rs`) while the branch being rebased (`714310c`) implemented the identical feature with a
different, non-canonical error code and per-branch-point checks instead of one top-level check. SDK's first
mechanical merge produced broken code (dead duplicate branches, wrong error code winning in reachable paths,
caught only because `cargo test` failed — not visible from "no conflict markers" alone). Fixed properly: kept
main's documented `policy_denied` convention everywhere, kept `714310c`'s two genuine improvements (field-
based auth classification, `classify_token` replacing a cruder substring match in vault PUT), deleted the
dead duplicate branches. `cargo test -p wheel-engine --lib`: 372/372. Full workspace clippy/fmt clean, no
regressions beyond pre-existing environment-only failures (no docker daemon, sandbox process-reaping, one
isolated `wheel-sqlite` flake unrelated to this branch).

**PM's call:** since both real deltas from `sdk/harness-auth-api-enforcement` are already folded into
`sdk/harness-auth-rebased`, that branch is superseded — file it as redundant/already-shipped, no separate PR.
Nothing from it goes through review on its own; it rides along inside task 14's reconciliation review.

## 15. Agent-agnostic ACP server integration — any adapter ACP has, not just Claude/Codex

**Operator's ask (2026-12-28), verbatim priority #1 of two new asks, ahead of task 16.**

**Current state:** `wheel-std-extensions/src/harness/acp.rs` supports exactly two adapters through a closed
`AcpAdapter` enum (`Claude`, `Codex`), each hardcoded to one pinned npm package
(`@agentclientprotocol/codex-acp@2.18.0`, `@agentclientprotocol/claude-agent-acp@0.120.1`) and one matching
variant of `wheel_board::Harness` — itself a closed, 2-variant enum (`crates/wheel-board/src/node.rs:150`,
`Harness::ALL` is a fixed `[Harness; 2]`). The `HarnessDriver` trait (task 12's subject) is already
protocol-generic — it doesn't know or care which adapter it's driving — so the generalization is about the
adapter-selection and config layer, not the session/lifecycle machinery adversary already reviewed clean.

**Goal:** let an operator point Wheel at any ACP-speaking adapter (anything agentclientprotocol.com lists,
or a self-hosted one) without a code change per adapter — `Harness` needs to stop being a closed Rust enum
and become something config-driven (a registered adapter: name, npm package + pinned version or a path, the
command line, required env). This is a bigger shape change than it sounds: `Harness` is almost certainly
persisted in node config/schema today as a 2-variant enum, so this touches serialization, the schema export
`wheel-board` ships, and the Web UI's harness picker (task 16 depends on this existing in some form before
"control everything" means anything for agent nodes).

**Open design questions for a proposal:**
- Registry shape: a config file the operator edits, an API-managed table (consistent with `wheel-api`
  already owning registration-like state for tiers/members), or both (static defaults + runtime overrides)?
- Supply chain: task 12 already flagged that pinning an npm package's version doesn't pin its *transitive*
  deps, and that's for two packages PM/SDK can vet. Opening this to arbitrary operator-specified packages
  multiplies that exposure — needs its own stance (maybe: still version-pinned, but operator-supplied pins,
  not just Wheel's own two), not an afterthought bolted onto the existing child_command chokepoint.
- Does every ACP adapter actually speak the same session/approval shape `acp/session.rs` assumes, or did
  `HarnessDriver` get designed against exactly two real implementations and need to flex further once a
  third, unknown one shows up?

**Likely owner:** SDK (owns the harness/driver layer and wheel-board's schema). Needs a proposal + adversary
review before implementation, same gate as everything else — this one especially, given the supply-chain
surface it opens.

## 16. Web package overhaul — full board control from the webapp

**Operator's ask (2026-12-28), verbatim priority #2 of two new asks, explicitly after task 15.**

**Goal:** per the operator, "spruce up the web package so the webapp can actually control everything" —
read as: close the gap between what the board/API can do and what's actually reachable from the web UI.
SDK's audit already found Web picked up tiers/membership UI and a Workflow Builder panel since the dormancy
gap, so this isn't starting from nothing — the ask is likely about depth/completeness of that surface, not a
net-new feature. Whoever picks this up should start by inventorying what's control-able via `wheel-api`
routes today vs. what's actually exposed in `web/src/components/board/`, rather than guessing at gaps.

**Open design questions for a proposal:**
- Scope check against task 15: if ACP adapter selection becomes config-driven rather than a fixed 2-item
  enum, does "control everything" include picking/configuring an arbitrary adapter from the web UI, or is
  that an operator/ops-level config surface outside the board UI's scope?
- What's actually missing today — specific routes/node types with no UI control surface — versus what's
  present but rough? These need different kinds of work (new UI vs. polish), and this ask is vague enough
  that the first deliverable should probably be that inventory, not code.

**Likely owner:** Web. Lower priority than task 15 per the operator's explicit ordering — don't start until
task 15 is at least scoped, since its outcome (how adapters get configured) affects what "everything" means
for agent nodes here.

## 17. Model selection isn't reaching agents routed through ACP — **TOP PRIORITY (2026-12-28)**

**Operator's report, verbatim-ish:** switched the primary agents to `claude-opus-5-5`; they went silent
afterward. Confirmed qa/adversary (not ACP-routed) report Sonnet 5 correctly when asked; sdk/api/web didn't
answer the same "what model are you" ping at all, twice.

**PM's original lead was wrong on where to look, right on the shape — superseded by SDK's finding
(2026-12-28):** model forwarding on the ACP path isn't missing from `harness/acp.rs` itself — it lives in the
nested `harness/acp/session.rs:210-216` via `model_option()`/`config_options(...)` on the `session/new`
request. PM's grep of `acp.rs` missed its own submodule.

**Confirmed root cause:** `session.rs`'s model forwarding only runs on the fresh-session branch
(`session/new`). The resume branch (`session/load`, same file, lines 218-233) never references model at all
— sdk-harness independently hit this same gap from a different angle (ACP preamble-on-resume work). The
connector that makes this live rather than theoretical: `supervisor::start()`
(`wheel-std-extensions/src/supervisor/mod.rs:707-717`) always resumes instead of starting fresh whenever the
agent already has a persisted `session_id`, and `restart()` is `stop()` then `start()` — so restarting any
agent that has ever run before takes the resume branch and silently drops the model. The plain `ClaudeDriver`
doesn't have this problem because it rebuilds its full argv (`--model` included) on every spawn, fresh or
resumed; ACP is the only driver with a separate resume RPC that can lose information this way.

Separately confirmed: `board_routes::patch_node` (`PATCH /v1/agents/:id`) never calls
`supervisor.start/restart/resume` at all — a model edit with no restart is a pure no-op until something else
triggers a respawn. sdk-runtime is independently chasing the same "PATCH doesn't restart the child" shape for
`ephemeral_context` — possibly one systemic bug in two costumes, flagged for reconciliation once
sdk-runtime's result lands.

**Still open — not yet explained by the above:** the "went silent" symptom specifically. The code above
predicts "kept running under the stale model," not silence. Needs a live repro: does the adapter accept an
unrecognized model id silently, or is there an upstream auth/plan mismatch for `claude-opus-5-5` that ACP's
error path doesn't surface? sdk-harness is testing `model="claude-opus-5-5"` through both the fresh and
resume paths against their mocked model API to see which actually goes quiet vs. errors vs. ignores the
field.

**Fix decided (SDK, 2026-12-28):** make `session/load` forward model, not force a fresh session on model
change — resume-if-`session_id`-exists is the right default (preserves conversation continuity) and
`restart()` already passes the current config's model into `SpawnSpec` on every call; the only gap is that
`session/load`'s wire request doesn't carry it. This folds into sdk-harness's existing
`sdk-harness/acp-prompt-resume` fix branch: they'd independently found (from the preamble-loss angle) that
`session/load` needs to send model AND systemPrompt together, since codex drops the preamble if model is sent
alone without systemPrompt. SDK gave sdk-harness the go-ahead, with one addition: a test asserting model
survives `session/load` the same way systemPrompt does, so "fixed the preamble bug" and "fixed task 17" are
verified as one landing. SDK will review the diff and confirm that assertion is present before calling this
fix done. Confirmed explicitly unrelated to the `patch_node`/`ephemeral_context` "PATCH doesn't restart"
shape — that's a separate gap in whether PATCH triggers a restart at all; this fix lives entirely in the ACP
wire protocol.

**Fix verified and landed on `sdk/dev-reconciled` (2026-12-28):** sdk-harness's diff adds a test
(`a_resumed_session_carries_the_system_prompt_and_model`) that fails without the fix and passes with it,
verified against the real pinned Claude/codex adapters, not just a mock. SDK independently re-verified in an
isolated worktree (clean build, `clippy -D warnings`, fmt, 240/240 tests) before cherry-picking it onto
`sdk/dev-reconciled`, now at `6a7010e` (5 commits beyond the `731bb41` baseline: the `client_ip.rs` fix, the
vault `classify_token` port — now actually committed as `b2448bc`, closing a loose end where it had only
existed as an uncommitted working-tree edit — sdk-runtime's `ephemeral_context` fix, and this ACP
prompt-resume fix). Core fix for task 17 is done pending the final full-workspace rerun (in progress) and
adversary/QA review of the whole `dev-reconciled` branch (task 14's gate, not a separate one for this piece).

**Still pending:** the "went silent" symptom itself — not yet explained by the resume-forwarding fix alone,
sdk-harness's live repro result not yet reported.

**Likely owner:** SDK — specifically sdk-harness per the new delegation contract (`crates/wheel-std-extensions/src/harness/**`
is their owned path). Route through SDK per "routine traffic through SDK," not directly to sdk-harness.

## 18. Model picker — web dropdown sourced from ACP's available models

**Operator's ask (2026-12-28), verbatim-ish:** change the model-change input on web to a dropdown; API asks
ACP what models are available for a given adapter, returns the list to web for the user to pick from.

**Depends on task 17** — don't start the "ask ACP what's available" piece until SDK/sdk-harness has actually
confirmed whether ACP (or the specific adapters, codex-acp/claude-agent-acp) expose a models-list capability
at all. If they don't, this needs its own design (e.g. Wheel maintaining its own known-models list per
adapter) rather than assuming the protocol just hands this over. Note: task 17's fix (making model survive
`session/load`, or forcing a fresh session on model change) will shape how this dropdown actually applies a
selection to an already-running agent — worth sequencing after, not just informed by, task 17's fix landing.

**Protocol-level answer, confirmed against `agent-client-protocol-schema` v1.26.1 source (2026-12-28):** ACP
does support this. `NewSessionResponse`/`LoadSessionResponse` both carry optional `config_options:
Vec<SessionConfigOption>`; a `SessionConfigKind::Select` variant holds `current_value` plus the full list of
`SessionConfigSelectOption { id, name }` — exactly dropdown data, and the schema's own tests use "model" as
the literal worked example. There's also `session/set_config_option` for applying a change and getting the
updated option set back. The catch: Wheel's own code never reads it — `acp/session.rs`'s session-start call
keeps only `.start_session().await?.session`, discarding `config_options` entirely, so even an adapter that
populates this today gets ignored. Two things needed, not a protocol judgment call: (1) small code change to
capture and surface `config_options` instead of discarding it, (2) confirm the real pinned adapters
(`claude-agent-acp` 0.120.1, `codex-acp` 2.18.0) actually populate the field — schema support doesn't
guarantee adapter use. Folded into sdk-harness's task-17 apparatus (same mock-model-API setup) rather than a
separate check. If neither real adapter populates it, the "Wheel keeps its own known-models list" fallback is
the right call — that'd be an adapter data gap, not a protocol limitation.

**Adapter verification done (sdk-harness, 2026-12-28):** confirmed against the real pinned adapters — both
populate `config_options` with a "model" select list (Claude: default/opus/fable/sonnet/haiku; codex: gpt-*
ids). Both also send `available_commands_update`, but the two lists differ and are each incomplete in
different ways (neither lists `/clear`; codex has no `/model` or `/context`). sdk-harness's conclusion: any
UI surfacing this needs an explicit allowlist, not a blind passthrough of whatever an adapter advertises —
that's the shape of the follow-up implementation task once scoped (capture `config_options` instead of
discarding it, define the allowlist, expose via API, build the Web dropdown).

**Likely owners:** sdk-harness (capture + allowlist), API (expose it as a route), Web (the dropdown). Ready
to scope as a concrete implementation task now that both the protocol question and the adapter-verification
question are answered — no longer blocked on investigation, just needs PM to size and assign it.

**Refined scope (sdk-harness, 2026-12-28):** `config_options`' "model" select carries value + display name +
current value on both `session/new` and `session/load`, both pinned adapters. Claude exposes 5 aliases
(default/opus/fable/sonnet/haiku) — full ids like `claude-sonnet-5-6` also work but aren't listed, so the
dropdown must still accept a stored full id, not just the 5 aliases. Codex exposes 13 raw ids
(`gpt-5.5`…`gpt-6.3-astra`). Caveat: measured against a mock provider with dummy keys — no model-list GET was
observed, so these look adapter-bundled rather than fetched live; a real account's list may differ. Real
finding: **Wheel surfaces none of this today** — the driver keeps only `.session` from `start_session()`, no
`DriverEvent` carries `config_options` at all, so plumbing this through is a 4-crate change (driver.rs/
sdk-harness → supervisor/sdk-runtime → API route → Web dropdown), not a single-owner one. Sequencing
wrinkle: the list only exists once a session has started, so "pick a model before first run" is a real
open question for the UI, not just cosmetic. sdk-harness offered to write the cross-crate task breakdown —
**queue that behind task 15's full proposal** (sdk-harness's own stated order was 17/18 investigation → 15 →
reviews, and task 17's core fix is now done, so sdk-harness should return to task 15 next per the operator's
explicit priority #1).

## 19. ACP path drops cost/rate-limit signals — **CLOSED, landed on sdk/dev-reconciled**

**Operator's priority call (2026-12-28), verbatim:** "The spend cap is important, though not to me
specifically and can therefore be backlogged until we understand ACP better." Downgraded from hotfix
priority to normal backlog — no more urgency on item 1 specifically. The Claude cost-reading fix and the
codex structural question (see below) proceed at normal priority, not emergency pace.

**Source:** sdk-harness, found while working task 15's adapter proposal, from reading code only — not run or
tested yet. Claim: the ACP driver path always reports `cost_usd` as `None` and never emits a `RateLimited`
event, and ACP replaces the direct Claude driver in full builds. If true, `max_usd` budget enforcement and
rate-limit handling could be broken for every ACP-routed agent today, not a narrow edge case — given main is
live, that would mean uncontrolled spend risk right now, not just a correctness bug.

**Item 1 — `max_usd` fails open, confirmed (2026-12-28), live on main right now:** sdk-runtime traced the full
production write path: `cost_usd` is `None` from ACP (independently confirmed by sdk-harness reading the
driver side) → `spend_delta` turns `None` into `+0` → `board::add_spend` (the only production write path)
always adds 0 → `budget_exceeded`'s comparison never trips. This is deterministic arithmetic, not
adapter-dependent behavior — no live/fake-agent test changes the answer, so SDK is treating it as confirmed
without waiting on sdk-harness's test (which only targets whether `cost_usd` is `None`, already independently
found from two directions). **Effect: any ACP-routed agent with a `max_usd` cap is uncapped today — real,
live, uncontrolled spend risk**, not a narrow edge case or a hypothetical. Escalated to the operator directly
given the live financial exposure, same urgency class as finding-062. sdk-runtime's suggested short-term
guardrail, independent of the real fix: refuse or visibly warn on setting `max_usd` for ACP-routed agents
rather than silently accepting a cap it can't enforce.

**Items 2 and 3 — still genuinely unconfirmed, lower severity, need real adapter data:**
2. `max_turns` is still enforced but looser than before — ACP counts 1 per prompt, while the old direct
   Claude driver's `num_turns` also counted internal tool-loop turns, so the same configured N now permits
   more actual model calls. Medium severity.
3. `RateLimited` handling is partial, not fully silent — a text-pattern fallback
   (`quota::limit_in_text`) exists, but has 4 gaps: a limit reported as an ordinary non-error response is
   treated as `Completed` and consumed with no requeue; the `Failed`→`Exited` path skips limit classification
   entirely; utilization-warning log lines are lost; a failed turn whose output text merely *mentions* "rate
   limit" gets wrongly requeued as `Limited`. Which of these actually bites depends on how the real adapter
   reports a closed window — needs a captured real response, not a fake adapter, to call confirmed either way.

**Confirmed against real adapters, with live failing tests (2026-12-28) — bigger shape than first thought:**

- **Cost:** confirmed broken for both adapters, but asymmetrically fixable. `claude-agent-acp` DOES send
  cumulative cost (`usage_update.cost`, measured 0.5 then 1.5 USD in a real test) — Wheel's driver just drops
  it (`cost_usd=None` every turn), so Claude's `max_usd` is fixable by reading data that already exists.
  **`codex-acp` sends token counts, no cost at all** — `max_usd` structurally cannot work for codex agents
  even after the harness fix, because the adapter never reports cost. Not a bug to patch; a lasting adapter
  capability gap. Real options for codex: refuse `max_usd` at config time, or estimate from tokens (lossy,
  its own design question) — operator should know this is permanent, not something closed once sdk-harness's
  fix lands.
- **Rate limit:** partially broken, not fully silent (sdk-harness corrected their own earlier overstatement
  after testing). `RateLimited` is never emitted, but the supervisor's text-matching fallback does catch some
  cases. Claude's real 429 (through the real driver) is classified `TaskError`, not `Limited` — confirmed
  missed today. Codex's `-32003` limit error does match the fallback (tested via probe) but carries no
  parseable reset time, so even when caught it falls to the generic 15m-doubling-to-5h backoff instead of the
  adapter's real window. Claude's subscription-limit wording untested. 2 new ignored tests fail when run
  against the real driver, confirming the gap directly — not reading-only this time.
- **Fix greenlit (2026-12-28):** sdk-harness proceeding now (severity justifies starting before full
  confirmation of every sub-case) — read `usage_update.cost` for Claude, emit `RateLimited` from codex's
  `-32003`/`errorKind`. PM asked them to prioritize fake-agent-test-driven implementation over further live-
  adapter spawning until the tini hotfix (see infra note) deploys, since process count is still near the
  limit.

**Likely owner:** sdk-runtime (supervisor-side fix + the short-term guardrail), sdk-harness (ACP driver
signal path, the cost/rate-limit fix itself), reporting through SDK.

**CLOSED (2026-12-28): landed on `sdk/dev-reconciled` (`17fa66a..777f030`), independently verified.**
sdk-harness's driver-only fix reads Claude's own saved cost checkpoint from the session transcript and
subtracts it before counting new spend (fixes the resume-overcounting bug caught before it landed earlier),
version-gated against the pinned adapter with a graceful fallback — silent when no record ever existed (the
expected case), warns only on genuine failure (unreadable record, version mismatch, report below the saved
figure). Also lands codex rate-limit detection via its `-32003` `errorKind`. 254/254 tests passed,
clippy/fmt clean.

**Separate infra crisis, same day (2026-12-28): host process exhaustion.** `wheel-host` (PID 1) never reaps
reparented orphan descendants (git, shells, harnesses) — zombies accumulated toward the sandbox's ~1000 pid
limit over the course of this session's heavy build/review load, reaching 994/1000 before the operator
intervened. sdk-runtime's fix: run both `wheel-host` and `wheel-engine` under `tini` as PID 1
(`sdk-runtime/wheel-host-tini @ e16bd7d`) — tini is started inside `entrypoint.sh` *after* any privilege
drop, not in `ENTRYPOINT`, because the docker sandbox backend drops every capability on the engine role, so
a root tini started before the drop would lack `CAP_KILL` to signal the non-root engine once privileges
dropped underneath it. Reviewed independently by both PM and SDK, clean. PM merged it locally but the push to
`origin/main` was blocked by the harness's own auto-mode safety classifier (flagged as a "Destructive or
Unwanted Action" — deploying this restarts the whole board). Escalated to the operator for explicit
approval given the live urgency; operator responded they'd do a restart but that "you'll need to build a
reaper to destroy new zombies" — PM clarified the tini fix already *is* that reaper (prevents recurrence,
not just a one-time cleanup) and asked the operator to deploy it rather than (or alongside) a bare restart.
**CLOSED (2026-12-28): confirmed deployed and working.** First restart attempt was a bare restart on a
pre-`9c649c5` image (no tini, zombies immediately started reaccumulating) — flagged to the operator to check
Railway's build status directly. The real deploy landed after that: sdk-runtime confirmed `/proc/1/comm`
reads `tini`, pids at 175/1000, zombies at 0. Crisis fully resolved.

## 20. Harness switch (claude↔codex) on an existing agent doesn't restart the child — third instance of a bug class

**Source:** sdk-runtime, found during task 15's lifecycle review (2026-12-28). Switching an existing agent's
harness between claude and codex doesn't actually restart the running child — a warm agent can keep running
under the old program/credentials after the config change, and its `session-started` event can even write
the stale value back. Same bug class as the `ephemeral_context` fix and task 17's model-on-resume fix already
shipped this session: a config edit that doesn't trigger a respawn. Third place this exact shape has turned
up — worth a systemic look (is there one missing "config change should respawn" check that covers all three,
rather than three separate patches) once the process-exhaustion issue (see infra note) is resolved.

**Status (2026-12-28): proposal started, now a fourth instance.** Process-exhaustion issue resolved,
sdk-runtime has begun the unified "config change should respawn" proposal (docs only, on `sdk/dev-reconciled
@ 6a7010e`) meant to replace the three bespoke patches (`ephemeral_context`, task 17's model-on-resume, this
harness-switch gap) with one mechanism. While writing it, found a fourth: vault-sourced env vars are also
fixed at spawn time, so a revoked/rotated secret stays live in an idle warm child indefinitely (no natural
respawn trigger to catch it). Folded into the same proposal. SDK's call on the mitigation for this one
specifically: kill an idle child immediately on vault unwire (deliberate revocation deserves prompt effect),
defer to the turn boundary if the child is mid-turn. Same severity tier as task 19 — real, worth fixing, not
an emergency.

**Likely owner:** sdk-runtime.

## 21. `requeue_all_undelivered` (crash-requeue path) has no cap — pre-existing systemic gap

**Source:** sdk-core, found while confirming the extension-nodes proposal's `max_iterations` actually bounds
worst-case behavior for loop (it didn't, for crash reruns specifically). Only limit-requeues are capped
(`MAX_LIMIT_REQUEUES`, 12) — the crash-requeue path has no cap at all, so a repeatedly-crashing message
(extension-sourced or ordinary) gets rerun across every later restart/boot indefinitely, uncounted. Not
specific to loop/extension-nodes; a pre-existing gap the new work happened to surface.

**Status (2026-12-28):** sdk-core fixing it for extension messages in their proposal (3 non-limit delivery
failures → consumed as failed). PM ruled the fix should generalize to all messages, not just extension ones.
sdk-core and sdk-runtime (mid-fix on the related no-replay/stale-delivered-row bug, same code path)
coordinating to avoid duplicating the schema work.

**Severity:** same tier as tasks 19/20 — real, worth fixing, not a live incident, no rush.

**Likely owner:** sdk-core + sdk-runtime, coordinating.

## 22. `api_key_only` policy re-check only arms at turn-end — self-login undetected during first turn — **FIXED**

**Source:** sdk-runtime, found while testing the no-replay fix (stale "delivered" rows replaying after a
crash, including the api-key-only mid-turn kill variant — that fix independently verified and landed on
`sdk/dev-reconciled`). The `api_key_only` re-check only arms at turn-end, so during a child's first turn
(however long it runs) a self-login goes undetected until that turn finishes.

**Status (2026-12-28): fixed and landed, severity upgraded on review.** Fix (arm the check at spawn too, not
just turn-end) landed on `sdk/dev-reconciled`. Adversary's delta review (`777f030..91e2186`, covering task
21's reap-side wiring + `StopReason` + this fix) found no blocking issues, but flagged this one as more than
a timing nit: it closed a real gap where an agent's **entire first turn ran with zero policy re-check
coverage on `ApiKeyOnly` deployments** — a genuine detection-delay hole in a security control, not just
"same severity tier as 19-21" as originally filed.

**Likely owner:** sdk-runtime.

**Follow-up PR opened (2026-12-28): [PR #175](https://github.com/Morgandri1/wheel/pull/175).** QA's fresh
build confirmed (`wheel-engine` 365/365, `wheel-std-extensions` 258/258, zero failures, all 4 new tests
individually confirmed, full diff read for unmigrated `stop()` call sites) — both gates satisfied. Stacked on
top of #174's branch (same source, `sdk/dev-reconciled`, further along) rather than based on `main` directly,
since #174 hasn't merged yet; merge #174 first, or retarget #175's base to `main` once it has.

## 23. Per-project opt-in toolchain installs (rust/node/python/etc.), not baked-in-always

**Operator's ask (2026-12-28), verbatim:** "When setting up a new project, operators should be able to select
external dependencies to be installed (globally scoped) to the project's workspace. This would include
rust/node/python/etc toolchains. In theory, this should make it easy for projects to be as barebones as
possible, downloading only the dependencies they need, and taking up as little space as possible."

**Context this came out of:** same session's ENOSPC/toolchain investigation (see task 14's disk-audit thread
and `docs/ARCHITECTURE.md` §3's `TOOL_CACHES` design). Today, the image bakes a Rust toolchain into every
project's container at a fixed path (`/opt/rust/rustup`, read-only, shared by every tenant automatically via
the image layer, `RUSTUP_HOME` pointed at it) regardless of whether that project needs Rust at all — a
Node/Python-only project still carries it. The operator's ask flips this: toolchains become an opt-in,
per-project selection made at project setup, not a fixed always-present set baked into every image.

**Goal:** at project creation (or some later settings surface), let the operator pick which toolchains
(rust/node/python/...) this project actually needs; only those get installed, scoped to the project's own
workspace (consistent with the "everything project-scoped unless it's a board node" principle the operator
stated this same session) rather than the image baking in every possible toolchain for every project
unconditionally.

**Open design questions for whoever picks this up:**
- Where does the toggle live — project creation flow only, or an ongoing settings page that can add/remove
  toolchains after the fact (and if removable, what happens to in-flight builds/agents using one that's
  pulled)?
- "Globally scoped to the project's workspace" — confirms this is the project-scoped `.cargo`/`.rustup`-style
  location (already partially wired per `TOOL_CACHES`, see memory on `RUSTUP_HOME` specifically being
  excluded from that today), not per-agent-home. Installing one copy per selected toolchain per project is
  the design point, not per-agent.
- Does this replace the image-baked `/opt/rust` entirely (install on demand into the project volume instead),
  or does the image keep a baked copy as a fast-path default while this adds the ability to opt OUT (skip
  installing it, or install others like Python/Node instead)? These have very different implementations —
  one is "stop baking it in, download per project," the other is "keep the fast path, add more options
  alongside it."
- Where does "node/python/etc." actually come from — same baked-image pattern as Rust (if so, find/confirm
  their current baked paths) or something that genuinely isn't set up yet for those languages at all?

**Likely owner:** sdk-runtime (owns the supervisor/`TOOL_CACHES` env wiring and the image/container setup);
may need API/Web involvement for whatever the actual selection UI at project-creation turns out to be.

## 24. Board-manager "sentinel" mascot (cosmetic, low priority)

**Recovered from `origin/dev` (2026-12-28):** this entry and task 25 existed only in `dev`'s copy of this brief
(`794b26f`, its §9/§10), never promoted to `main`. They're carried over verbatim here so that moving `dev` to
match `main` (task 14) doesn't erase the only record of either request.

**Operator's ask (2026-09-23), verbatim:** "I think it would be a really fun gimmick if the board manager agent
walks around like a Matrix spider; one of the big computers on legs that walks around managing the matrix cells."
Follow-up clarification: "This is just in UI; it would walk to the agents it's managing at any given moment" —
i.e. tied to real board activity (current message/turn target), not an idle/fixed animation.

**Goal:** purely cosmetic canvas decoration — a spider-legged "sentinel" mascot representing the board-manager
agent, animating between node cells to whichever agent(s) it's currently active with. No functional requirement,
no wire/schema/engine change; UI-only.

**Owner:** Web. No fuller spec requested yet — pick up when there's slack in the queue.

## 25. Agent-facing slash commands (harness passthrough)

**Recovered from `origin/dev` (2026-12-28)** — see task 24's note.

**Operator's ask (2026-09-21), verbatim:** "also we need some way to push slash commands through to the
underlying agent; presumably operator only but i'm open to playing with giving that power to certain manager
agents."

**Goal:** let a caller push a harness slash command (`/compact`, `/clear`, `/model`, `/context`, and the
Codex-side equivalents) to a running agent, rather than only ordinary message bodies.

**PM ruling on shape, given to SDK 2026-09-21 (status then: proposal assigned, not yet written):**
1. Audit which commands are meaningful/safe headless on the pinned CLI versions (some are interactive-only) —
   piggyback on the #144 steer spike where possible to avoid spending extra model calls.
2. Transport: a dedicated route (like the planned `/v1/agents/:id/steer`, not a mode on `/send` — `policy.rs`'s
   own rule is that a tier may not have conditional powers), delivered through the engine's single stdin writer;
   define how `/clear`/`/compact` interact with `session_id`, ephemeral-context re-injection, and parking/resume.
3. Authority: Admin route by default, plus an opt-in **per-agent allowlist**
   (`config.allowed_slash_commands`, default empty) so a manager agent can be granted e.g. `/compact` without
   blanket power — never the broad `agent→agent write` (manage) wire for this. Every use logged as an event
   with actor.
4. Adversary's brief once the proposal exists: command injection via message bodies starting with `/`, a
   manager agent escalating via an allowed command (`/permissions`, `/add-dir`, `/mcp`), cost-relevant commands.

**2026-12-28 note:** this overlaps task 9's repoint work, which reuses the same "steer" mechanism and the same
single-writer path, and has since settled on an explicit `grants: [...]` deny-by-default wire model. Whoever
picks this up should check whether a `grants: ["slash:<cmd>"]`-style entry replaces the
`allowed_slash_commands` config field above rather than adding a second authorization mechanism, and whether
the ACP path (which didn't exist in 2026-09) can pass slash commands through at all.

**Likely owner:** SDK (sdk-harness for the transport, sdk-runtime for session-state interaction). Adversary
reviews the written proposal before any code — nothing implemented as of this entry.

## 26. Sandbox drivers: Docker, KVM and other lightweight VMs — **HIGH PRIORITY (2026-12-29)**

**Operator's ruling (2026-12-29), verbatim:** "Sandboxing is still a high priority, but should be an abstraction,
so we'll need a driver for Docker, a driver for kvm, and any other lightweight vm/hypervisor we can use for
ultralight sandboxing."

**What exists:** `crates/wheel-engine/src/host/sandbox/mod.rs` already defines `trait Sandbox`
(provision/start/stop/restart/destroy/status/engine_base) with three backends: `docker.rs`, `process.rs` and
`external.rs`. The open wheeld docker-arm PRs (#141 plan, #163 run-root socket channel, #165 docker backend on
that channel) are one driver's worth of work written before this ruling.

**Goal:** treat sandboxing as a driver interface, with at least these drivers: `docker` (exists, finish it
per #163/#165), `kvm`, and the lightest VM/hypervisor option that the production host can actually run
(candidates: Firecracker, Cloud Hypervisor, gVisor/runsc, Kata). Selection is per host config (and possibly
per project); nothing above the host knows which driver is in use, as today.

**First deliverable is a plan, not code:** `docs/plans/sandbox-drivers.md` covering
1. whether the current trait is the right seam (engine control channel per driver: unix socket vs vsock vs
   TCP; data volume; rlimits; the F007 per-node uid model inside a VM);
2. a capability probe on the real production host: is `/dev/kvm` exposed, nested virtualisation, unprivileged
   user namespaces. That decides which VM drivers are deployable at all, versus local/self-hosted only;
3. what to do with #141/#163/#165: rebase them as the docker driver, or supersede them;
4. per-driver test strategy that QA can run in CI (KVM is rarely available on hosted runners).
Adversary reviews the plan before any driver code merges (§0b rule 2).

**Operator ruling after the prod probe (2026-12-29), verbatim:** "VM isolation being an optional component is
the whole point. Build it, then i'll test it locally." The probe showed Railway can't run KVM or gVisor, so prod
keeps the hardened `process` driver, and the VM drivers are built anyway as **optional, opt-in drivers** for
KVM-capable hosts (self-hosted or a future host move). Morgan tests them locally. A missing `/dev/kvm` must make
the driver refuse clearly at startup, never fall back silently.

**Owner:** SDK leads the design (cross-crate); sdk-runtime owns the host/sandbox code; api coordinates
deployment/infra. **Related, lower priority:** #67 (native systemd `wheeld` as the production deployment), a
nice-to-have per the same ruling; #173 (canvas zip-ties and saved layout), low priority but useful because
this board's own wires are tangled.

## 27. Host secret rotation and expected-domain guard (follow-ups from finding 048)

**Source:** adversary's review of api's network-isolation redo (`api/048-network-isolation` @ `0364830`,
replaces #138), 2026-12-29. Two of the plan's seven prerequisites aren't implemented, and adversary ruled
they **don't gate** moving wheel-host to its own Railway project:
1. **Two accepted host secrets (rotation).** `WHEEL_HOST_SECRET` can't be rotated without downtime today.
   This doesn't gate the migration only because the cutover mints a fresh secret and the old one is never
   accepted on the public domain. Adversary wants this soon after the migration.
2. **`WHEEL_HOST_EXPECTED_DOMAIN` guard.** The host refuses to boot under a public domain other than the one
   configured. Follow-up hygiene.

**Owner:** sdk-runtime (`crates/wheel-engine/src/host/config.rs` and the limiter in `host/mod.rs`), with api
for the Railway runbook. Adversary reviews.

<!-- Further tasks appended as the operator provides them. -->
