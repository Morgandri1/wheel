"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { useRef, useState, type PointerEvent as ReactPointerEvent } from "react";
import type { Point } from "@/lib/edge-geometry";
import { bandLength } from "@/lib/zip-tie-geometry";
import type { ZipTie } from "@/lib/zip-ties";

const THICKNESS = 8;
/** Below this, in flow pixels, a press is a click that selects the tie, not a drag. */
const DRAG_SLOP = 3;

/**
 * The ties themselves: a band across each tie's lanes, positioned in flow coordinates (the canvas
 * renders this inside xyflow's ViewportPortal). Drag a band to move the stretch; click it for its
 * controls. Moving only commits on release, so a drag is one save, not one per pointer move.
 */
export function ZipTieLayer({
  ties,
  selectedId,
  toFlow,
  onSelect,
  onMove,
  onReorient,
  onRemove,
}: {
  ties: ZipTie[];
  selectedId: string | null;
  /** Screen → flow coordinates; the canvas passes xyflow's `screenToFlowPosition`. */
  toFlow: (p: Point) => Point;
  onSelect: (id: string | null) => void;
  onMove: (id: string, at: Point) => void;
  onReorient: (id: string) => void;
  onRemove: (id: string) => void;
}) {
  const [drag, setDrag] = useState<{ id: string; at: Point } | null>(null);
  const grab = useRef<{ id: string; offset: Point; start: Point; at: Point | null } | null>(null);

  const down = (t: ZipTie) => (e: ReactPointerEvent) => {
    e.stopPropagation();
    e.currentTarget.setPointerCapture?.(e.pointerId);
    const p = toFlow({ x: e.clientX, y: e.clientY });
    grab.current = { id: t.id, offset: { x: p.x - t.at.x, y: p.y - t.at.y }, start: p, at: null };
  };

  const move = (e: ReactPointerEvent) => {
    const g = grab.current;
    if (!g) return;
    const p = toFlow({ x: e.clientX, y: e.clientY });
    if (!g.at && Math.hypot(p.x - g.start.x, p.y - g.start.y) < DRAG_SLOP) return;
    g.at = { x: p.x - g.offset.x, y: p.y - g.offset.y };
    setDrag({ id: g.id, at: g.at });
  };

  const up = (e: ReactPointerEvent) => {
    const g = grab.current;
    grab.current = null;
    if (!g) return;
    e.stopPropagation();
    if (g.at) onMove(g.id, g.at);
    else onSelect(g.id === selectedId ? null : g.id);
    setDrag(null);
  };

  return (
    <>
      {ties.map((t) => {
        const at = drag?.id === t.id ? drag.at : t.at;
        const across = bandLength(t.edges.length);
        // A horizontal stretch carries wires left-right, so its band stands upright across them.
        const [w, h] = t.orientation === "horizontal" ? [THICKNESS, across] : [across, THICKNESS];
        const selected = t.id === selectedId;
        return (
          <div
            key={t.id}
            className="nodrag nopan absolute"
            style={{ left: at.x, top: at.y, transform: "translate(-50%, -50%)", pointerEvents: "all" }}
          >
            <div
              role="button"
              aria-label={`Zip tie of ${t.edges.length} wires. Drag to move; click for options.`}
              data-testid="zip-tie"
              data-tie-id={t.id}
              data-orientation={t.orientation}
              onPointerDown={down(t)}
              onPointerMove={move}
              onPointerUp={up}
              className="cursor-grab rounded-[2px] border active:cursor-grabbing"
              style={{
                width: w,
                height: h,
                background: "var(--panel-2)",
                borderColor: selected ? "var(--accent)" : "var(--rule-strong)",
              }}
            />
            {selected ? (
              <div
                className="plate absolute left-1/2 top-full mt-2 flex -translate-x-1/2 gap-1 whitespace-nowrap p-1"
                data-testid="zip-tie-controls"
              >
                <button
                  type="button"
                  data-testid="btn-zip-tie-rotate"
                  className="h-6 rounded-control border border-rule px-2 text-micro text-ink-dim hover:text-ink"
                  onClick={() => onReorient(t.id)}
                >
                  {t.orientation === "horizontal" ? "Run vertically" : "Run horizontally"}
                </button>
                <button
                  type="button"
                  data-testid="btn-zip-tie-remove"
                  className="h-6 rounded-control border border-rule px-2 text-micro text-ink-dim hover:text-ink"
                  onClick={() => {
                    onRemove(t.id);
                    onSelect(null);
                  }}
                >
                  Untie
                </button>
              </div>
            ) : null}
          </div>
        );
      })}
    </>
  );
}
