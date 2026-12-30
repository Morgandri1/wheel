// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { describe, expect, it } from "vitest";
import {
  envFromVaults,
  envPending,
  envPendingNarrows,
  envNameProblem,
  initialInject,
  skippedEnv,
  drawnWireInject,
  UNRESOLVED_WIRE_END,
  isReservedEnvName,
  modeWording,
  toolFillKeys,
  vaultWireBadge,
  vaultWireSource,
} from "./vault-wire";
import type { WheelNode } from "@/lib/schema";

const vault = (name: string, keys: string[], id = name) => ({ id, name, type: "vault", config: { keys } }) as unknown as WheelNode;
const node = (type: string, wires: unknown[] = [], extra: object = {}) =>
  ({ id: type, name: type, type, wires, ...extra }) as unknown as WheelNode;

describe("which wires have a mode", () => {
  it("is a read wire to a vault from an agent, script, tool or MCP server", () => {
    for (const from of ["agent", "script", "tool", "mcp"] as const) expect(vaultWireSource(from, "vault", "read")).toBe(from);
    expect(vaultWireSource("endpoint", "vault", "read")).toBeNull();
    expect(vaultWireSource("agent", "vault", "write")).toBeNull();
    expect(vaultWireSource("agent", "ctx", "read")).toBeNull();
  });
});

describe("the mode wording", () => {
  it("uses the plan's sentences for an agent", () => {
    expect(modeWording("read", "agent")).toBe(
      "This agent can read every value in this vault (wheel secret get), and all of them are in its environment.",
    );
    expect(modeWording("inject", "agent")).toBe(
      "Only the selected values are put in this agent's environment. It cannot fetch others. Anything in its environment can be read by the agent and its AI provider.",
    );
  });

  it("names the node kind, and speaks of fills for a tool", () => {
    expect(modeWording("inject", "script")).toContain("this script's environment");
    expect(modeWording("inject", "mcp")).toContain("this MCP server's environment");
    expect(modeWording("read", "tool")).toBe("This tool's vault fills may name any key in this vault.");
    expect(modeWording("inject", "tool")).toBe("This tool's vault fills may name only the selected keys.");
  });
});

describe("env var names", () => {
  it("accept capitals, digits and underscores, not starting with a digit", () => {
    expect(envNameProblem("GH_TOKEN")).toBeNull();
    expect(envNameProblem("_X1")).toBeNull();
    expect(envNameProblem("gh_token")).not.toBeNull();
    expect(envNameProblem("1X")).not.toBeNull();
    expect(envNameProblem("A-B")).not.toBeNull();
  });

  it.each([
    "PATH", "HOME", "USER", "SHELL", "TMPDIR", "LANG", "LC_ALL", "TZ", "CLAUDE_CONFIG_DIR", "CODEX_HOME",
    "IS_SANDBOX", "CARGO_HOME", "CARGO_TARGET_DIR", "RUSTUP_HOME", "PNPM_HOME", "XDG_DATA_HOME",
    "NPM_CONFIG_CACHE", "PLAYWRIGHT_BROWSERS_PATH", "PUPPETEER_CACHE_DIR", "UV_CACHE_DIR", "PIP_CACHE_DIR",
    "WHEEL_TOKEN_FILE", "CLAUDE_CODE_OAUTH_REFRESH_TOKEN", "CLAUDE_CODE_OAUTH_SCOPES",
  ])("refuse %s, which the engine sets or relies on", (name) => {
    expect(envNameProblem(name)).toBe(`${name} is reserved: the engine sets or relies on it.`);
  });

  it.each([
    "PERLLIB", "RUBYOPT", "RUBYLIB", "JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "BASH_ENV", "ENV", "IFS",
    "SHELLOPTS", "GLIBC_TUNABLES", "GCONV_PATH", "LOCALDOMAIN", "HOSTALIASES", "RES_OPTIONS",
    "LD_PRELOAD", "DYLD_INSERT_LIBRARIES", "NODE_OPTIONS", "PYTHONPATH", "PERL5OPT", "GIT_SSH_COMMAND",
    "SSH_AUTH_SOCK", "MALLOC_CONF",
  ])("refuse %s, which changes how code loads", (name) => {
    expect(envNameProblem(name)).toBe(`${name} is reserved: it changes how a process loads code or configuration.`);
  });

  it.each([
    "SSL_CERT_FILE", "SSL_CERT_DIR", "CURL_CA_BUNDLE", "REQUESTS_CA_BUNDLE", "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL", "HTTPS_PROXY", "NO_PROXY", "ALL_PROXY",
  ])("refuse %s, which changes trust or routing", (name) => {
    expect(envNameProblem(name)).toBe(`${name} is reserved: it changes where traffic goes or what TLS is trusted.`);
  });

  it("refuse NODE_EXTRA_CA_CERTS: the NODE_ prefix has no exception", () => {
    expect(isReservedEnvName("NODE_EXTRA_CA_CERTS")).toBe(true);
    expect(envNameProblem("NODE_EXTRA_CA_CERTS")).not.toBeNull();
  });

  it("treat a lower-case proxy name as reserved too", () => {
    expect(isReservedEnvName("https_proxy")).toBe(true);
  });

  it("allow a safe name that only looks close", () => {
    expect(isReservedEnvName("GITHUB_TOKEN")).toBe(false);
    expect(isReservedEnvName("PROXY_URL")).toBe(false);
  });
});

describe("what a wire drawn in the UI starts with", () => {
  const keys = vault("keys", ["CLAUDE_CODE_OAUTH_TOKEN", "CODEX_API_KEY", "GITHUB_TOKEN"]);

  it("is the inference keys the vault holds, for an agent", () => {
    expect(initialInject("agent", node("agent"), keys)).toEqual([{ key: "CLAUDE_CODE_OAUTH_TOKEN" }, { key: "CODEX_API_KEY" }]);
    expect(initialInject("agent", node("agent"), vault("other", ["GITHUB_TOKEN"]))).toEqual([]);
  });

  it("is nothing, for a script or an MCP server", () => {
    expect(initialInject("script", node("script"), keys)).toEqual([]);
    expect(initialInject("mcp", node("mcp"), keys)).toEqual([]);
  });

  it("is the keys the tool's fills already name in this vault, for a tool", () => {
    const tool = node("tool", [], {
      config: {
        operations: [
          { id: "a", method: "GET", path: "/", params: [
            { name: "Authorization", location: "header", fill: { mode: "vault", vault_ref: "keys/GITHUB_TOKEN" } },
            { name: "x", location: "query", fill: { mode: "vault", vault_ref: "other/X" } },
            { name: "y", location: "query", fill: { mode: "agent" } },
          ] },
          { id: "b", method: "GET", path: "/b", params: [{ name: "Authorization", location: "header", fill: { mode: "vault", vault_ref: "keys/GITHUB_TOKEN" } }] },
          { id: "c", method: "GET", path: "/c" },
        ],
      },
    });
    expect(toolFillKeys(tool, "keys")).toEqual(["GITHUB_TOKEN"]);
    expect(initialInject("tool", tool, keys)).toEqual([{ key: "GITHUB_TOKEN" }]);
    expect(toolFillKeys(node("agent"), "keys")).toEqual([]);
  });
});

describe("an agent's environment from its vault wires", () => {
  const creds = vault("creds", ["CLAUDE_CODE_OAUTH_TOKEN", "PATH"], "v1");
  const gh = vault("gh", ["GITHUB_TOKEN"], "v2");

  const skipped = (agent: WheelNode, skipped_env: unknown) => ({ ...agent, state: { kind: "agent", status: "idle", skipped_env } }) as unknown as WheelNode;

  it("is every key of a read wire, marked skipped where the engine says it skipped it", () => {
    const agent = skipped(node("agent", [{ to: "v1", type: "read" }]), [{ vault: "creds", key: "PATH", reason: "reserved" }]);
    expect(envFromVaults(agent, [agent, creds])).toEqual([
      { env: "CLAUDE_CODE_OAUTH_TOKEN", vault: "creds", key: "CLAUDE_CODE_OAUTH_TOKEN", mode: "read", skipped: null },
      { env: "PATH", vault: "creds", key: "PATH", mode: "read", skipped: "reserved name" },
    ]);
  });

  it("is the selected keys of an inject wire, under their env names, with a missing key marked", () => {
    const agent = skipped(
      node("agent", [{ to: "v2", type: "read", inject: [{ key: "GITHUB_TOKEN", env: "GH_TOKEN" }, { key: "GONE" }] }]),
      [{ vault: "gh", key: "GONE", reason: "missing" }],
    );
    expect(envFromVaults(agent, [agent, gh])).toEqual([
      { env: "GH_TOKEN", vault: "gh", key: "GITHUB_TOKEN", mode: "inject", skipped: null },
      { env: "GONE", vault: "gh", key: "GONE", mode: "inject", skipped: "not in the vault" },
    ]);
  });

  it("marks nothing skipped until the engine reports a spawn, however the names look", () => {
    const agent = node("agent", [{ to: "v1", type: "read" }]);
    expect(envFromVaults(agent, [agent, creds]).map((r) => r.skipped)).toEqual([null, null]);
    expect(skippedEnv(skipped(agent, "garbage"))).toEqual([]);
  });

  it("matches a skip on vault and key both", () => {
    const agent = skipped(node("agent", [{ to: "v1", type: "read" }]), [{ vault: "other", key: "PATH", reason: "reserved" }]);
    expect(envFromVaults(agent, [agent, creds]).map((r) => r.skipped)).toEqual([null, null]);
  });

  it("ignores wires to anything that is not a vault, and an empty inject list gives nothing", () => {
    const agent = node("agent", [{ to: "v2", type: "read", inject: [] }, { to: "c", type: "read" }, { to: "gone", type: "read" }]);
    expect(envFromVaults(agent, [agent, gh, node("ctx")])).toEqual([]);
  });
});

describe("what a vault wire says on the board", () => {
  it("names read mode on an agent or script wire, and nothing on a tool's plain read", () => {
    expect(vaultWireBadge("agent", { to: "v", type: "read" })).toBe("read: all keys");
    expect(vaultWireBadge("script", { to: "v", type: "read" })).toBe("read: all keys");
    expect(vaultWireBadge("tool", { to: "v", type: "read" })).toBeNull();
  });

  it("counts the keys of an inject wire", () => {
    expect(vaultWireBadge("agent", { to: "v", type: "read", inject: [{ key: "A" }, { key: "B" }] })).toBe("inject 2");
    expect(vaultWireBadge("mcp", { to: "v", type: "read", inject: [] })).toBe("inject 0");
  });

  it("says nothing on a wire that is not a vault wire", () => {
    expect(vaultWireBadge(null, { to: "c", type: "read" })).toBeNull();
  });
});

describe("an agent whose env is waiting for the park", () => {
  it("is read from the engine's state, and nothing else", () => {
    const withState = (state: unknown) => ({ id: "a", name: "a", type: "agent", state }) as unknown as WheelNode;
    expect(envPending(withState({ kind: "agent", status: "running", env_pending: true }))).toBe(true);
    expect(envPending(withState({ kind: "agent", status: "running" }))).toBe(false);
    expect(envPending(withState(null))).toBe(false);
    expect(envPending(withState(undefined))).toBe(false);
  });

  it("knows a pending change narrows only when the engine says so, and treats silence as unknown", () => {
    const withState = (state: unknown) => ({ id: "a", name: "a", type: "agent", state }) as unknown as WheelNode;
    const pending = { kind: "agent", status: "running", env_pending: true };
    expect(envPendingNarrows(withState({ ...pending, env_pending_narrows: true }))).toBe("yes");
    expect(envPendingNarrows(withState({ ...pending, env_pending_narrows: false }))).toBe("no");
    expect(envPendingNarrows(withState(pending))).toBe("unknown");
    expect(envPendingNarrows(withState({ kind: "agent", status: "parked", env_pending_narrows: true }))).toBe("no");
    expect(envPendingNarrows(withState(null))).toBe("no");
  });
});

describe("the inject a drawn wire is created with", () => {
  const agent = node("agent");
  const keys = vault("keys", ["CLAUDE_CODE_OAUTH_TOKEN", "GITHUB_TOKEN"]);
  const byId = new Map([agent, keys].map((n) => [n.id, n]));

  it("starts a drawn agent → vault wire on the inference keys", () => {
    expect(drawnWireInject(byId, agent.id, keys.id, "read")).toEqual([{ key: "CLAUDE_CODE_OAUTH_TOKEN" }]);
  });

  it("sends no inject on a wire that is not a vault wire", () => {
    expect(drawnWireInject(byId, keys.id, agent.id, "send")).toBeUndefined();
  });

  it("refuses the draw, rather than create a read wire, when an end is not on the board", () => {
    expect(() => drawnWireInject(byId, agent.id, "gone", "read")).toThrow(UNRESOLVED_WIRE_END);
    expect(() => drawnWireInject(byId, "gone", keys.id, "read")).toThrow(UNRESOLVED_WIRE_END);
  });
});
