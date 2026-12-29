// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { type BoardWires, UNSAVED_WARNING, useZipTies } from "./use-zip-ties";
import { readTies, serializeTies } from "@/lib/zip-tie-storage";
import type { ZipTie } from "@/lib/zip-ties";

const toast = vi.hoisted(() => vi.fn());
vi.mock("@/components/ui/toast", () => ({ toast }));

const KEY = "wheel.zipTies.p1";
const of = (projectId: string, ...ids: string[]): BoardWires => ({ projectId, ids: new Set(ids) });
const tie = (id: string, edges: string[], at = { x: 10, y: 20 }): ZipTie => ({
  id,
  edges,
  orientation: "horizontal",
  at,
});

beforeEach(() => {
  window.localStorage.clear();
  toast.mockReset();
});
afterEach(() => vi.restoreAllMocks());

describe("useZipTies", () => {
  it("ties wires and keeps the tie across a reload", () => {
    const { result } = renderHook(() => useZipTies("p1", of("p1", "a", "b", "c")));
    act(() => result.current.tie(["a", "b"], { x: 1, y: 2 }, "horizontal"));
    expect(result.current.ties).toHaveLength(1);
    expect(result.current.ties[0]!.edges).toEqual(["a", "b"]);

    const reloaded = renderHook(() => useZipTies("p1", of("p1", "a", "b", "c")));
    expect(reloaded.result.current.ties).toEqual(result.current.ties);
  });

  it("saves a move, a reorientation and an untie, each as it happens", () => {
    window.localStorage.setItem(KEY, serializeTies([tie("t", ["a", "b"])]));
    const { result } = renderHook(() => useZipTies("p1", of("p1", "a", "b")));

    act(() => result.current.move("t", { x: 300, y: 400 }));
    expect(readTies("p1")[0]!.at).toEqual({ x: 300, y: 400 });

    act(() => result.current.reorient("t"));
    expect(readTies("p1")[0]!.orientation).toBe("vertical");

    act(() => result.current.remove("t"));
    expect(readTies("p1")).toEqual([]);
    expect(window.localStorage.getItem(KEY)).toBeNull();
  });

  it("drops a deleted wire from its tie, saves that, and leaves other ties alone", () => {
    window.localStorage.setItem(
      KEY,
      serializeTies([tie("t1", ["a", "b", "c"]), tie("t2", ["d", "e"])]),
    );
    // "b" was deleted from the board.
    const { result } = renderHook(() => useZipTies("p1", of("p1", "a", "c", "d", "e")));
    expect(result.current.ties.map((t) => t.edges)).toEqual([["a", "c"], ["d", "e"]]);
    expect(readTies("p1").map((t) => t.edges)).toEqual([["a", "c"], ["d", "e"]]);
  });

  it("removes a tie left with one wire", () => {
    window.localStorage.setItem(KEY, serializeTies([tie("t", ["a", "b"])]));
    const { result } = renderHook(() => useZipTies("p1", of("p1", "a")));
    expect(result.current.ties).toEqual([]);
    expect(readTies("p1")).toEqual([]);
  });

  it("hides but never erases ties while the board has no wires yet (still loading)", () => {
    window.localStorage.setItem(KEY, serializeTies([tie("t", ["a", "b"])]));
    const { result, rerender } = renderHook(({ wires }) => useZipTies("p1", wires), {
      initialProps: { wires: of("p1") },
    });
    expect(result.current.ties).toEqual([]);
    expect(readTies("p1")).toHaveLength(1);

    rerender({ wires: of("p1", "a", "b") });
    expect(result.current.ties).toHaveLength(1);
  });

  it("says once, not on every change, when the browser won't save ties", () => {
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("QuotaExceededError");
    });
    const { result } = renderHook(() => useZipTies("p1", of("p1", "a", "b", "c", "d")));
    act(() => result.current.tie(["a", "b"], { x: 0, y: 0 }, "horizontal"));
    act(() => result.current.tie(["c", "d"], { x: 0, y: 0 }, "horizontal"));
    // The ties still work for this session.
    expect(result.current.ties).toHaveLength(2);
    expect(toast).toHaveBeenCalledTimes(1);
    expect(toast).toHaveBeenCalledWith(UNSAVED_WARNING, "error");
  });

  it("loads the other project's ties when the project changes", () => {
    window.localStorage.setItem("wheel.zipTies.p2", serializeTies([tie("other", ["x", "y"])]));
    const { result, rerender } = renderHook(({ id, wires }) => useZipTies(id, wires), {
      initialProps: { id: "p1", wires: of("p1", "a", "b") },
    });
    expect(result.current.ties).toEqual([]);
    rerender({ id: "p2", wires: of("p2", "x", "y") });
    expect(result.current.ties.map((t) => t.id)).toEqual(["other"]);
  });

  it("keeps the next project's ties when the project changes without a remount", () => {
    window.localStorage.setItem(KEY, serializeTies([tie("mine", ["a", "b"])]));
    window.localStorage.setItem("wheel.zipTies.p2", serializeTies([tie("theirs", ["x", "y"])]));
    const { result, rerender } = renderHook(({ id, wires }) => useZipTies(id, wires), {
      initialProps: { id: "p1", wires: of("p1", "a", "b") },
    });
    rerender({ id: "p2", wires: of("p2", "x", "y") });
    expect(result.current.ties.map((t) => t.id)).toEqual(["theirs"]);
    expect(readTies("p2").map((t) => t.id)).toEqual(["theirs"]);
    expect(readTies("p1").map((t) => t.id)).toEqual(["mine"]);
  });

  it("keeps the next project's ties when the project changes a render before its wires do", () => {
    window.localStorage.setItem(KEY, serializeTies([tie("mine", ["a", "b"])]));
    window.localStorage.setItem("wheel.zipTies.p2", serializeTies([tie("theirs", ["x", "y"])]));
    const wiresOfP1 = of("p1", "a", "b");
    const { result, rerender } = renderHook(({ id, wires }) => useZipTies(id, wires), {
      initialProps: { id: "p1", wires: wiresOfP1 },
    });
    rerender({ id: "p2", wires: wiresOfP1 });
    expect(readTies("p2").map((t) => t.id)).toEqual(["theirs"]);
    rerender({ id: "p2", wires: of("p2", "x", "y") });
    expect(result.current.ties.map((t) => t.id)).toEqual(["theirs"]);
    expect(readTies("p2").map((t) => t.id)).toEqual(["theirs"]);
  });

  it("keeps the next project's ties while the board re-emits the previous project's wires", () => {
    window.localStorage.setItem("wheel.zipTies.p2", serializeTies([tie("theirs", ["x", "y"])]));
    const { result, rerender } = renderHook(({ id, wires }) => useZipTies(id, wires), {
      initialProps: { id: "p1", wires: of("p1", "a", "b") },
    });
    rerender({ id: "p2", wires: of("p1", "a", "b") });
    rerender({ id: "p2", wires: of("p1", "a", "b") });
    expect(readTies("p2").map((t) => t.id)).toEqual(["theirs"]);
    rerender({ id: "p2", wires: of("p2", "x", "y") });
    expect(result.current.ties.map((t) => t.id)).toEqual(["theirs"]);
    expect(readTies("p2").map((t) => t.id)).toEqual(["theirs"]);
  });

  it("keeps a project's ties when it is left and returned to before the other board loads", () => {
    window.localStorage.setItem(KEY, serializeTies([tie("mine", ["a", "b"])]));
    const { result, rerender } = renderHook(({ id, wires }) => useZipTies(id, wires), {
      initialProps: { id: "p1", wires: of("p1", "a", "b") },
    });
    rerender({ id: "p2", wires: of("p1", "a", "b") });
    rerender({ id: "p1", wires: of("p1", "a", "b") });
    expect(result.current.ties.map((t) => t.id)).toEqual(["mine"]);
    rerender({ id: "p1", wires: of("p1", "a", "b", "c") });
    expect(result.current.ties.map((t) => t.id)).toEqual(["mine"]);
    expect(readTies("p1").map((t) => t.id)).toEqual(["mine"]);
  });

  it("leaves out a project's wires on every later switch, not only the next one", () => {
    window.localStorage.setItem("wheel.zipTies.p3", serializeTies([tie("third", ["x", "y"])]));
    const { rerender } = renderHook(({ id, wires }) => useZipTies(id, wires), {
      initialProps: { id: "p1", wires: of("p1", "a", "b") },
    });
    rerender({ id: "p2", wires: of("p1", "a", "b") });
    rerender({ id: "p3", wires: of("p1", "a", "b") });
    rerender({ id: "p3", wires: of("p1", "a", "b") });
    expect(readTies("p3").map((t) => t.id)).toEqual(["third"]);
  });

  it("goes A to B and back without either project losing its ties", () => {
    window.localStorage.setItem(KEY, serializeTies([tie("mine", ["a", "b"])]));
    window.localStorage.setItem("wheel.zipTies.p2", serializeTies([tie("theirs", ["x", "y"])]));
    const { result, rerender } = renderHook(({ id, wires }) => useZipTies(id, wires), {
      initialProps: { id: "p1", wires: of("p1", "a", "b") },
    });
    rerender({ id: "p2", wires: of("p2", "x", "y") });
    rerender({ id: "p1", wires: of("p1", "a", "b") });
    expect(result.current.ties.map((t) => t.id)).toEqual(["mine"]);
    expect(readTies("p1").map((t) => t.id)).toEqual(["mine"]);
    expect(readTies("p2").map((t) => t.id)).toEqual(["theirs"]);
  });

  it("never prunes against wires from another project's board, even ones it has not seen", () => {
    window.localStorage.setItem("wheel.zipTies.p2", serializeTies([tie("theirs", ["x", "y"])]));
    const { result, rerender } = renderHook(({ id, wires }) => useZipTies(id, wires), {
      initialProps: { id: "p1", wires: of("p1", "a", "b") },
    });
    rerender({ id: "p2", wires: of("p1", "a", "b", "new") });
    expect(result.current.ties).toEqual([]);
    expect(readTies("p2").map((t) => t.id)).toEqual(["theirs"]);
    rerender({ id: "p2", wires: of("p2", "x", "y") });
    expect(result.current.ties.map((t) => t.id)).toEqual(["theirs"]);
  });

  it("matches the board's project id to the route's regardless of case", () => {
    window.localStorage.setItem(KEY, serializeTies([tie("mine", ["a", "b"])]));
    const { result } = renderHook(() => useZipTies("p1", of("P1", "a", "b")));
    expect(result.current.ties.map((t) => t.id)).toEqual(["mine"]);
  });

  it("shows nothing and saves nothing before the board says whose it is", () => {
    window.localStorage.setItem(KEY, serializeTies([tie("mine", ["a", "b"])]));
    const { result } = renderHook(() => useZipTies("p1", { projectId: null, ids: new Set(["c"]) }));
    expect(result.current.ties).toEqual([]);
    expect(readTies("p1").map((t) => t.id)).toEqual(["mine"]);
  });

  it("ignores a malformed saved layout instead of failing", () => {
    window.localStorage.setItem(KEY, "{not json");
    const { result } = renderHook(() => useZipTies("p1", of("p1", "a", "b")));
    expect(result.current.ties).toEqual([]);
  });
});
