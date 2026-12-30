"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import {
  BaseEdge,
  EdgeLabelRenderer,
  getBezierPath,
  useInternalNode,
  type EdgeProps,
  type InternalNode,
} from "@xyflow/react";
import { memo } from "react";
import { WIRE_META } from "@/lib/node-meta";
import type { WireType } from "@/lib/schema";
import type { Box } from "@/lib/edge-geometry";
import { wirePath, type WirePath } from "@/lib/wire-path";
import type { TieLane } from "@/lib/zip-tie-geometry";

export interface WireData extends Record<string, unknown> {
  wireType: WireType;
  injection: boolean;
  fromName: string;
  toName: string;
  onRemove: () => void;
  /** This wire's lane in a zip tie, if it is in one. Visual only. */
  lane?: TieLane;
  /** A vault wire's mode, as the board shows it (task 31). */
  vaultBadge?: string | null;
}

function boxOf(n: InternalNode | undefined): Box | null {
  if (!n?.measured?.width) return null;
  return {
    x: n.internals.positionAbsolute.x,
    y: n.internals.positionAbsolute.y,
    width: n.measured.width,
    height: n.measured.height ?? 0,
  };
}

/**
 * Wire styling carries the type twice — colour and stroke — so the board stays readable
 * without relying on colour alone.
 *   read       thin solid
 *   write      thick solid
 *   send       dashed
 *   injection  doubled line with ticks (ctx → agent: prepended, not delivered)
 *   vault      a badge naming the mode
 */
function WireEdgeInner({
  id,
  source,
  target,
  sourceX,
  sourceY,
  targetX,
  targetY,
  sourcePosition,
  targetPosition,
  data,
  selected,
}: EdgeProps) {
  const { wireType, injection, fromName, toName, onRemove, lane, vaultBadge } = data as WireData;
  const meta = WIRE_META[wireType];

  // Anchor each end to the side facing the other node (or, tied, the tie's stretch), rather than
  // always right-to-left. A node dragged to the left of its source used to get a wire that looped
  // around both plates.
  const sourceBox = boxOf(useInternalNode(source));
  const targetBox = boxOf(useInternalNode(target));

  // Falls back to xyflow's own handle coordinates while a node is still unmeasured, so a wire
  // never vanishes waiting for geometry.
  let drawn: WirePath;
  if (sourceBox && targetBox) {
    drawn = wirePath(sourceBox, targetBox, lane);
  } else {
    const [p, x, y] = getBezierPath({
      sourceX,
      sourceY,
      sourcePosition,
      targetX,
      targetY,
      targetPosition,
      curvature: 0.32,
    });
    drawn = { path: p, labelX: x, labelY: y };
  }
  const { path, labelX, labelY } = drawn;

  const width = wireType === "write" ? 2.6 : 1.5;

  return (
    <>
      {injection ? (
        <>
          <BaseEdge
            id={id}
            path={path}
            style={{ stroke: meta.color, strokeWidth: 4.5, opacity: 0.28 }}
          />
          <BaseEdge
            id={`${id}-core`}
            path={path}
            style={{
              stroke: meta.color,
              strokeWidth: 1.4,
              strokeDasharray: "1 5",
              strokeLinecap: "round",
            }}
          />
        </>
      ) : (
        <BaseEdge
          id={id}
          path={path}
          style={{
            stroke: meta.color,
            strokeWidth: selected ? width + 1 : width,
            strokeDasharray: meta.dash === "0" ? undefined : meta.dash,
          }}
        />
      )}

      <EdgeLabelRenderer>
        {/* No text on the wire: the legend names the types once, and repeating it per edge turned
            a board into a wall of words. The stroke still carries the type twice (colour and
            dash), and this stays as the hover/selection target so a wire can still be removed. */}
        <div
          data-testid={`wire-${fromName}-${toName}-${wireType}`}
          data-wire-type={wireType}
          className="group pointer-events-auto absolute -translate-x-1/2 -translate-y-1/2 p-2"
          style={{ transform: `translate(-50%,-50%) translate(${labelX}px,${labelY}px)` }}
        >
          {vaultBadge ? (
            <span
              data-testid={`wire-vault-${fromName}-${toName}`}
              className="pointer-events-none absolute left-1/2 top-full -translate-x-1/2 whitespace-nowrap border border-[var(--rule)] bg-[var(--panel-1)] px-1 text-micro text-ink-dim"
            >
              {vaultBadge}
            </span>
          ) : null}
          <button
            onClick={onRemove}
            title={`Remove ${wireType} wire ${fromName} → ${toName}`}
            aria-label={`Remove ${wireType} wire ${fromName} to ${toName}`}
            // Invisible AND inert until revealed. An opacity-0 button still takes clicks, which
            // would mean deleting a wire by clicking something you cannot see — so visibility and
            // clickability are turned on together, never separately.
            className={`flex h-4 w-4 items-center justify-center border bg-[var(--panel-1)] text-micro leading-none transition-opacity focus-visible:pointer-events-auto focus-visible:opacity-100 group-hover:pointer-events-auto group-hover:opacity-100 ${
              selected ? "opacity-100" : "pointer-events-none opacity-0"
            }`}
            style={{ borderColor: meta.color, color: meta.color }}
          >
            ×
          </button>
        </div>
      </EdgeLabelRenderer>
    </>
  );
}

export const WireEdge = memo(WireEdgeInner);
