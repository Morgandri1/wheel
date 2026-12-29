// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { Position, getBezierPath } from "@xyflow/react";
import { floatingEndpoints, type Box, type Side } from "@/lib/edge-geometry";
import { tiedWirePath, type TieLane } from "@/lib/zip-tie-geometry";

const SIDE_TO_POSITION: Record<Side, Position> = {
  top: Position.Top,
  right: Position.Right,
  bottom: Position.Bottom,
  left: Position.Left,
};

export interface WirePath {
  path: string;
  /** Where the wire's remove button sits. */
  labelX: number;
  labelY: number;
}

/**
 * The drawn path of a wire between two measured nodes. Untied, it is the floating curve that
 * leaves each node on the side facing the other. In a zip tie, it runs through its own lane of
 * the tie's straight stretch instead. Either way only the drawing changes: the wire, its
 * endpoints and what it allows are the same.
 */
export function wirePath(source: Box, target: Box, lane?: TieLane): WirePath {
  if (lane) {
    const { path, entry, exit } = tiedWirePath(source, target, lane);
    // A quarter of the way along the lane, not its middle: the middle is under the tie's band.
    return {
      path,
      labelX: entry.x + (exit.x - entry.x) / 4,
      labelY: entry.y + (exit.y - entry.y) / 4,
    };
  }
  const f = floatingEndpoints(source, target);
  const [path, labelX, labelY] = getBezierPath({
    sourceX: f.source.x,
    sourceY: f.source.y,
    sourcePosition: SIDE_TO_POSITION[f.sourceSide],
    targetX: f.target.x,
    targetY: f.target.y,
    targetPosition: SIDE_TO_POSITION[f.targetSide],
    curvature: 0.32,
  });
  return { path, labelX, labelY };
}
