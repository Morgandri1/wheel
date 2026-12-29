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

/** The board's wire ids, with the project whose board they were read from. */
export interface BoardWires {
  projectId: string | null;
  ids: ReadonlySet<string>;
}

/**
 * A project's zip ties in this browser: read once per project, shown with stale wires dropped, and
 * written back after every change. Nothing here touches the engine; a tie is drawing only.
 *
 * `board` is the board's current wire ids. Wires read from another project's board count as no
 * wires at all, and while there are none (still loading, say) ties are hidden but never erased —
 * `settleTies` refuses to treat an empty board as "everything deleted". So one project's ties are
 * never judged against another project's wires, whatever order a switch arrives in.
 */
export function useZipTies(projectId: string, board: BoardWires) {
  // The ties are held with the project they were read for, and re-read during render on a switch,
  // before any effect can save the previous project's ties under the new one.
  const [store, setStore] = useState(() => ({ projectId, ties: readTies(projectId) }));
  if (store.projectId !== projectId) setStore({ projectId, ties: readTies(projectId) });
  const stored = store.projectId === projectId ? store.ties : NONE;
  const wires = sameProject(board.projectId, projectId) ? board.ids : NO_WIRES;
  const setStored = useCallback((ties: ZipTie[]) => setStore({ projectId, ties }), [projectId]);

  const warned = useRef(false);
  const persist = useCallback(
    (next: ZipTie[]) => {
      if (writeTies(projectId, next) || warned.current) return;
      warned.current = true;
      toast(UNSAVED_WARNING, "error");
    },
    [projectId],
  );

  const { shown, save } = useMemo(() => settleTies(stored, wires), [stored, wires]);

  // A wire that was deleted leaves its tie (or the whole tie, if fewer than two remain). Saved so
  // the cleanup sticks, but only once the board has actually loaded.
  useEffect(() => {
    if (!save) return;
    setStored(shown);
    persist(shown);
  }, [save, shown, persist, setStored]);

  const change = useCallback(
    (next: ZipTie[]) => {
      setStored(next);
      persist(next);
    },
    [persist, setStored],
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

const NONE: ZipTie[] = [];
const NO_WIRES: ReadonlySet<string> = new Set();

/** Engine and route both carry the API's project uuid; case is the only way they could differ. */
function sameProject(a: string | null, b: string): boolean {
  return a !== null && a.toLowerCase() === b.toLowerCase();
}

function newTieId(): string {
  return typeof crypto !== "undefined" && "randomUUID" in crypto
    ? crypto.randomUUID()
    : `tie-${Date.now()}-${Math.random().toString(36).slice(2)}`;
}
