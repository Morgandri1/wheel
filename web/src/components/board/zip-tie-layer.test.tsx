// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { ZipTieLayer } from "./zip-tie-layer";
import type { ZipTie } from "@/lib/zip-ties";

// jsdom has no PointerEvent, and without one fireEvent.pointer* sends a bare Event with no
// clientX/clientY. A MouseEvent carrying a pointerId is all this layer reads.
beforeAll(() => {
  class PointerEventStub extends MouseEvent {
    pointerId: number;
    constructor(type: string, init: PointerEventInit = {}) {
      super(type, init);
      this.pointerId = init.pointerId ?? 0;
    }
  }
  vi.stubGlobal("PointerEvent", PointerEventStub);
});
afterAll(() => vi.unstubAllGlobals());

afterEach(cleanup);

const tie = (over: Partial<ZipTie> = {}): ZipTie => ({
  id: "t1",
  edges: ["a", "b", "c"],
  orientation: "horizontal",
  at: { x: 100, y: 50 },
  ...over,
});

function setup(props: { ties?: ZipTie[]; selectedId?: string | null } = {}) {
  const handlers = {
    onSelect: vi.fn(),
    onMove: vi.fn(),
    onReorient: vi.fn(),
    onRemove: vi.fn(),
  };
  // Screen and flow coordinates are the same here, so the test reads in plain numbers.
  render(
    <ZipTieLayer
      ties={props.ties ?? [tie()]}
      selectedId={props.selectedId ?? null}
      toFlow={(p) => p}
      {...handlers}
    />,
  );
  return handlers;
}

const band = () => screen.getByTestId("zip-tie");
const press = (x: number, y: number) => fireEvent.pointerDown(band(), { clientX: x, clientY: y, pointerId: 1 });
const drag = (x: number, y: number) => fireEvent.pointerMove(band(), { clientX: x, clientY: y, pointerId: 1 });
const release = (x: number, y: number) => fireEvent.pointerUp(band(), { clientX: x, clientY: y, pointerId: 1 });

describe("ZipTieLayer", () => {
  it("draws one band per tie, at the tie, standing across a horizontal stretch's lanes", () => {
    setup({ ties: [tie(), tie({ id: "t2", orientation: "vertical", at: { x: 300, y: 300 } })] });
    const [h, v] = screen.getAllByTestId("zip-tie");
    expect(h!.dataset.orientation).toBe("horizontal");
    expect(parseFloat(h!.style.height)).toBeGreaterThan(parseFloat(h!.style.width));
    expect(parseFloat(v!.style.width)).toBeGreaterThan(parseFloat(v!.style.height));
    expect((h!.parentElement as HTMLElement).style.left).toBe("100px");
    expect((h!.parentElement as HTMLElement).style.top).toBe("50px");
  });

  it("selects a tie on a click, and offers its controls only once selected", () => {
    const h = setup();
    expect(screen.queryByTestId("zip-tie-controls")).toBeNull();
    press(100, 50);
    release(100, 50);
    expect(h.onSelect).toHaveBeenCalledWith("t1");
    expect(h.onMove).not.toHaveBeenCalled();
  });

  it("treats a few pixels of jitter as a click, not a move", () => {
    const h = setup();
    press(100, 50);
    drag(101, 51);
    release(101, 51);
    expect(h.onMove).not.toHaveBeenCalled();
    expect(h.onSelect).toHaveBeenCalledWith("t1");
  });

  it("moves the tie with the pointer, keeping the grab point, and commits once on release", () => {
    const h = setup();
    // Grab 10px right of the tie's centre, then carry it 200 right and 100 down.
    press(110, 50);
    drag(160, 80);
    drag(310, 150);
    // While dragging, the band follows without committing anything.
    expect((band().parentElement as HTMLElement).style.left).toBe("300px");
    expect(h.onMove).not.toHaveBeenCalled();
    release(310, 150);
    expect(h.onMove).toHaveBeenCalledTimes(1);
    expect(h.onMove).toHaveBeenCalledWith("t1", { x: 300, y: 150 });
    expect(h.onSelect).not.toHaveBeenCalled();
  });

  it("deselects a selected tie when it is clicked again", () => {
    const h = setup({ selectedId: "t1" });
    press(100, 50);
    release(100, 50);
    expect(h.onSelect).toHaveBeenCalledWith(null);
  });

  it("rotates and unties a selected tie from its controls", () => {
    const h = setup({ selectedId: "t1" });
    expect(screen.getByTestId("btn-zip-tie-rotate").textContent).toBe("Run vertically");
    fireEvent.click(screen.getByTestId("btn-zip-tie-rotate"));
    expect(h.onReorient).toHaveBeenCalledWith("t1");

    fireEvent.click(screen.getByTestId("btn-zip-tie-remove"));
    expect(h.onRemove).toHaveBeenCalledWith("t1");
    expect(h.onSelect).toHaveBeenCalledWith(null);
  });

  it("ignores pointer movement that didn't start on a band", () => {
    const h = setup();
    drag(500, 500);
    release(500, 500);
    expect(h.onMove).not.toHaveBeenCalled();
    expect(h.onSelect).not.toHaveBeenCalled();
  });
});
