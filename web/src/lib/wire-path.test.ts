// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { describe, expect, it } from "vitest";
import { wirePath } from "./wire-path";
import { lanesById, LANE_GAP } from "./zip-tie-geometry";
import type { ZipTie } from "./zip-ties";

const box = (x: number, y: number) => ({ x, y, width: 190, height: 60 });

/** The straight stretch of a tied path: the `L x1,y1` after the first curve, and where it started. */
function stretch(path: string) {
  const m = /C [^C]* ([-\d.]+),([-\d.]+) L ([-\d.]+),([-\d.]+)/.exec(path);
  if (!m) throw new Error(`no straight stretch in ${path}`);
  const [, ex, ey, xx, xy] = m.map(Number);
  return { entry: { x: ex!, y: ey! }, exit: { x: xx!, y: xy! } };
}

describe("wirePath", () => {
  // Two wires, side by side, both going left to right.
  const a = { source: box(0, 0), target: box(600, 40) };
  const b = { source: box(0, 200), target: box(600, 160) };
  const tie: ZipTie = { id: "t", edges: ["a", "b"], orientation: "horizontal", at: { x: 395, y: 130 } };
  const lanes = lanesById([tie]);

  it("draws an untied wire as the floating curve between the two nodes", () => {
    const p = wirePath(a.source, a.target);
    expect(p.path.startsWith("M")).toBe(true);
    expect(p.path).toContain("C");
    expect(p.path).not.toContain("L");
  });

  it("runs tied wires through separate, parallel lanes of the stretch", () => {
    const sa = stretch(wirePath(a.source, a.target, lanes.get("a")).path);
    const sb = stretch(wirePath(b.source, b.target, lanes.get("b")).path);
    // Parallel and horizontal: each lane is level along its whole stretch.
    expect(sa.entry.y).toBe(sa.exit.y);
    expect(sb.entry.y).toBe(sb.exit.y);
    // Distinct lanes exactly one lane gap apart, centred on the tie.
    expect(Math.abs(sa.entry.y - sb.entry.y)).toBeCloseTo(LANE_GAP);
    expect((sa.entry.y + sb.entry.y) / 2).toBeCloseTo(tie.at.y);
    // Same extent, in the wires' own direction (source on the left).
    expect(sa.entry.x).toBe(sb.entry.x);
    expect(sa.entry.x).toBeLessThan(sa.exit.x);
  });

  it("follows the tie when it moves", () => {
    const moved = lanesById([{ ...tie, at: { x: 395, y: 300 } }]);
    const s = stretch(wirePath(a.source, a.target, moved.get("a")).path);
    expect(s.entry.y).toBeCloseTo(300 - LANE_GAP / 2);
  });

  it("turns the stretch upright when the tie is reoriented", () => {
    const upright = lanesById([{ ...tie, orientation: "vertical" }]);
    const s = stretch(wirePath(a.source, a.target, upright.get("a")).path);
    expect(s.entry.x).toBe(s.exit.x);
    expect(s.entry.y).not.toBe(s.exit.y);
  });

  it("goes back to the untied drawing, unchanged, once the wire leaves the tie", () => {
    expect(wirePath(a.source, a.target, undefined)).toEqual(wirePath(a.source, a.target));
  });

  it("keeps the remove button off the tie's band", () => {
    const lane = lanes.get("a")!;
    const p = wirePath(a.source, a.target, lane);
    expect(Math.abs(p.labelX - tie.at.x)).toBeGreaterThan(20);
  });
});
