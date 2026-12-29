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
  // The ties are held with the project they were read for. Every wire the hook has accepted as a
  // project's own is remembered against that project; a wire id names its nodes' uuids, so it never
  // belongs to any other. On a switch, wires owned by some OTHER project are left out, however often
  // or in whatever order the board re-emits them, and while nothing else is live the board counts as
  // "not loaded yet". Returning to a project excludes none of its own wires. All of this is settled
  // during render, before any effect runs, so the prune below can never judge one project's ties
  // against another project's wires and save the result over either.
  const owners = useRef(new Map<string, string>());
  const [store, setStore] = useState<TieStore>(() => ({ projectId, ties: readTies(projectId), foreign: null }));
  if (store.projectId !== projectId) {
    setStore({ projectId, ties: readTies(projectId), foreign: ownedByOthers(owners.current, projectId) });
  }
  const current = store.projectId === projectId;
  const stored = current ? store.ties : NONE;
  const wires = useMemo(
    () => (current ? withoutWires(liveEdges, store.foreign) : NO_WIRES),
    [current, liveEdges, store.foreign],
  );
  useEffect(() => {
    for (const id of wires) owners.current.set(id, projectId);
  }, [wires, projectId]);
  const setStored = useCallback(
    (ties: ZipTie[]) => setStore((prev) => ({ ...prev, projectId, ties })),
    [projectId],
  );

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

interface TieStore {
  projectId: string;
  ties: ZipTie[];
  foreign: ReadonlySet<string> | null;
}

const NONE: ZipTie[] = [];
const NO_WIRES: ReadonlySet<string> = new Set();

function ownedByOthers(owners: ReadonlyMap<string, string>, projectId: string): ReadonlySet<string> {
  const ids = new Set<string>();
  for (const [id, owner] of owners) if (owner !== projectId) ids.add(id);
  return ids;
}

function withoutWires(live: ReadonlySet<string>, gone: ReadonlySet<string> | null): ReadonlySet<string> {
  if (!gone || gone.size === 0) return live;
  return new Set([...live].filter((id) => !gone.has(id)));
}

function newTieId(): string {
  return typeof crypto !== "undefined" && "randomUUID" in crypto
    ? crypto.randomUUID()
    : `tie-${Date.now()}-${Math.random().toString(36).slice(2)}`;
}
