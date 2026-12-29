// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { toast } from "@/components/ui/toast";
import type { Point } from "@/lib/edge-geometry";
import { readTies, writeTies } from "@/lib/zip-tie-storage";
import {
  moveTie,
  reorientTie,
  settleTies,
  tieEdges,
  untie,
  type Orientation,
  type ZipTie,
} from "@/lib/zip-ties";

export const UNSAVED_WARNING = "This browser won't store zip ties, so they'll be gone after a reload.";

/**
 * A project's zip ties in this browser: read once per project, shown with stale wires dropped, and
 * written back after every change. Nothing here touches the engine; a tie is drawing only.
 *
 * `liveEdges` is the board's current wire ids. While it is empty (still loading, say) ties are
 * hidden but never erased — `settleTies` refuses to treat an empty board as "everything deleted".
 */
export function useZipTies(projectId: string, liveEdges: ReadonlySet<string>) {
  const [stored, setStored] = useState<ZipTie[]>(() => readTies(projectId));
  const loadedFor = useRef(projectId);
  useEffect(() => {
    if (loadedFor.current === projectId) return;
    loadedFor.current = projectId;
    setStored(readTies(projectId));
  }, [projectId]);

  const warned = useRef(false);
  const persist = useCallback(
    (next: ZipTie[]) => {
      if (writeTies(projectId, next) || warned.current) return;
      warned.current = true;
      toast(UNSAVED_WARNING, "error");
    },
    [projectId],
  );

  const { shown, save } = useMemo(() => settleTies(stored, liveEdges), [stored, liveEdges]);

  // A wire that was deleted leaves its tie (or the whole tie, if fewer than two remain). Saved so
  // the cleanup sticks, but only once the board has actually loaded.
  useEffect(() => {
    if (!save) return;
    setStored(shown);
    persist(shown);
  }, [save, shown, persist]);

  const change = useCallback(
    (next: ZipTie[]) => {
      setStored(next);
      persist(next);
    },
    [persist],
  );

  return {
    ties: shown,
    tie: (edgeIds: string[], at: Point, orientation: Orientation) =>
      change(tieEdges(shown, edgeIds, at, orientation, newTieId())),
    move: (id: string, at: Point) => change(moveTie(shown, id, at)),
    reorient: (id: string) => change(reorientTie(shown, id)),
    remove: (id: string) => change(untie(shown, id)),
  };
}

function newTieId(): string {
  return typeof crypto !== "undefined" && "randomUUID" in crypto
    ? crypto.randomUUID()
    : `tie-${Date.now()}-${Math.random().toString(36).slice(2)}`;
}
