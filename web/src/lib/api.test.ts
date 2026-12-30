// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError, applyBoard, engineApi, projects } from "./api";

/**
 * The client wiring for `api-paths`: an id taken from the route never shapes the path, and a
 * refused id never reaches fetch at all — it answers like the 404 it would have been.
 */
const ID = "0d9f2c1e-7b4a-4c3d-9e8f-1a2b3c4d5e6f";
let fetchMock: ReturnType<typeof vi.fn>;

beforeEach(() => {
  fetchMock = vi.fn(async () => new Response("{}", { headers: { "content-type": "application/json" } }));
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => vi.unstubAllGlobals());

const urlOf = (i = 0) => (fetchMock.mock.calls[i] as [string])[0];

describe("a project id from the route", () => {
  it.each([
    ["the board", () => engineApi("../../auth/me").board()],
    ["a project", () => projects.get("p1")],
    ["a lifecycle action", () => projects.start("x/../../auth")],
    ["board apply", () => applyBoard("%2e%2e", {}, true)],
  ])("that is not a UUID never reaches fetch for %s", async (_label, call) => {
    const refusal = await call().catch((e: unknown) => e);
    expect(refusal).toBeInstanceOf(ApiError);
    expect((refusal as ApiError).status).toBe(404);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("that is a UUID reaches the proxy as one segment", async () => {
    await engineApi(ID).board();
    expect(urlOf()).toBe(`/api/wheel/v1/projects/${ID}/engine/v1/board`);
  });
});

describe("other ids", () => {
  it("are encoded as a single segment", async () => {
    await engineApi(ID).deleteNode("a/../b");
    expect(urlOf()).toBe(`/api/wheel/v1/projects/${ID}/engine/v1/nodes/a%2F..%2Fb`);
  });

  it("go in the query, encoded, where the engine expects them there", async () => {
    await engineApi(ID).chest("c1").remove("dir/a b.txt");
    expect(urlOf()).toBe(`/api/wheel/v1/projects/${ID}/engine/v1/chests/c1/blob?key=dir%2Fa+b.txt`);
  });

  it("keep the vault key a single segment", async () => {
    await engineApi(ID).putSecret("v1", "ANTHROPIC_API_KEY", "sk");
    expect(urlOf()).toBe(`/api/wheel/v1/projects/${ID}/engine/v1/vault/v1/ANTHROPIC_API_KEY`);
  });
});


it("deletes a vault key through the project proxy and accepts an empty 204", async () => {
  fetchMock.mockResolvedValueOnce(new Response(null, { status: 204 }));
  await engineApi(ID).deleteSecret("v1", "GITHUB_TOKEN");
  expect(urlOf()).toBe(`/api/wheel/v1/projects/${ID}/engine/v1/vault/v1/GITHUB_TOKEN`);
  expect((fetchMock.mock.calls[0] as [string, RequestInit])[1].method).toBe("DELETE");
});

it("creates a vault wire with its inject list, and leaves inject out otherwise", async () => {
  await engineApi(ID).createWire("a1", "v1", "read", [{ key: "GITHUB_TOKEN", env: "GH_TOKEN" }]);
  await engineApi(ID).createWire("a1", "c1", "read");
  const bodies = fetchMock.mock.calls.map((c) => JSON.parse(String((c as [string, RequestInit])[1].body)));
  expect(bodies).toEqual([
    { from: "a1", to: "v1", type: "read", inject: [{ key: "GITHUB_TOKEN", env: "GH_TOKEN" }] },
    { from: "a1", to: "c1", type: "read" },
  ]);
});

it("interrupts an agent's turn with POST /v1/agents/:id/interrupt", async () => {
  await engineApi(ID).agent("a1").interrupt();
  expect(urlOf()).toBe(`/api/wheel/v1/projects/${ID}/engine/v1/agents/a1/interrupt`);
  expect((fetchMock.mock.calls[0] as [string, RequestInit])[1].method).toBe("POST");
});

it("changes a vault wire's mode with PATCH /v1/wires, null meaning read", async () => {
  await engineApi(ID).patchWire("a1", "v1", "read", [{ key: "K" }]);
  await engineApi(ID).patchWire("a1", "v1", "read", null);
  expect(urlOf()).toBe(`/api/wheel/v1/projects/${ID}/engine/v1/wires`);
  const sent = fetchMock.mock.calls.map((c) => {
    const init = (c as [string, RequestInit])[1];
    return { method: init.method, body: JSON.parse(String(init.body)) };
  });
  expect(sent).toEqual([
    { method: "PATCH", body: { from: "a1", to: "v1", type: "read", inject: [{ key: "K" }] } },
    { method: "PATCH", body: { from: "a1", to: "v1", type: "read", inject: null } },
  ]);
});
