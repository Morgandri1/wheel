"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import {
  Background,
  BackgroundVariant,
  Controls,
  MiniMap,
  ReactFlow,
  ReactFlowProvider,
  ViewportPortal,
  useReactFlow,
  type Connection,
  type Edge,
  type Node as RFNode,
  type NodeChange,
} from "@xyflow/react";
import "@xyflow/react/dist/base.css";
import { useCallback, useEffect, useMemo, useRef, useState, type MouseEvent as ReactMouseEvent } from "react";
import { NodePlate, type PlateData } from "@/components/board/node-plate";
import { WireEdge, type WireData } from "@/components/board/wire-edge";
import { Palette } from "@/components/board/palette";
import { WirePopover } from "@/components/board/wire-popover";
import { WireInspector } from "@/components/board/wire-inspector";
import { CommandPalette } from "@/components/board/command-palette";
import { ZipTieLayer } from "@/components/board/zip-tie-layer";
import { useZipTies } from "@/components/board/use-zip-ties";
import { NODE_META } from "@/lib/node-meta";
import { lanesById } from "@/lib/zip-tie-geometry";
import { planTie, spansOf, togglePick } from "@/lib/zip-ties";
import {
  canConnect,
  connectionRefusal,
  isInjection,
  wireTypesFrom,
  type RegisteredKinds,
} from "@/lib/wire-matrix";
import { clampPosition, suggestName } from "@/lib/validate";
import { drawnWireInject, vaultWireBadge, vaultWireSource } from "@/lib/vault-wire";
import { dropOverride, settleOverrides, storedPosition } from "@/lib/drag-overrides";
import { newNodeInput } from "@/lib/node-defaults";
import { useBoardStore } from "@/store/board";
import { toast, toastError } from "@/components/ui/toast";
import { stopCurrentTurn, stopOutcomeMessage } from "@/components/inspector/env-pending";
import type { EngineApi } from "@/lib/api";
import type { InjectKey, NodeType, Position, WheelNode, WireType } from "@/lib/schema";

const nodeTypes = { plate: NodePlate };
const edgeTypes = { wire: WireEdge };

interface CanvasProps {
  nodes: WheelNode[];
  api: EngineApi;
  onChanged: () => void;
  /** Keys this browser's zip ties, which are per project. */
  projectId: string;
  /** The project the engine says `nodes` came from; zip ties ignore wires from any other board. */
  boardProjectId: string | null;
  /** `EngineInfo.node_kinds`. Empty until engine info loads, so extension wiring fails closed. */
  nodeKinds?: RegisteredKinds;
  /** The caller's tier on this project; decides what is offered, never what is allowed. */
  tier?: string;
}

const NO_KINDS: RegisteredKinds = [];

function CanvasInner({ nodes, api, onChanged, projectId, boardProjectId, nodeKinds = NO_KINDS, tier }: CanvasProps) {
  const { screenToFlowPosition, getViewport, setCenter } = useReactFlow();
  const wrapper = useRef<HTMLDivElement>(null);
  const select = useBoardStore((s) => s.select);
  const selectedNodeId = useBoardStore((s) => s.selectedNodeId);
  const openTab = useBoardStore((s) => s.openTab);
  const pendingWire = useBoardStore((s) => s.pendingWire);
  const setPendingWire = useBoardStore((s) => s.setPendingWire);
  /** An engine refusal for the wire being drawn, kept beside the popover rather than in a toast. */
  const [wireError, setWireError] = useState<{ code: string; message: string } | null>(null);

  const byId = useMemo(() => new Map(nodes.map((n) => [n.id, n])), [nodes]);
  const takenNames = useMemo(() => nodes.map((n) => n.name), [nodes]);

  /** Positions being dragged right now; they win over the server's copy until drag ends. */
  const [dragged, setDragged] = useState<Record<string, Position>>({});
  const [measured, setMeasured] = useState<Record<string, { width: number; height: number }>>({});

  useEffect(() => {
    setDragged((prev) => settleOverrides(prev, nodes));
  }, [nodes]);
  const [confirmDelete, setConfirmDelete] = useState<WheelNode | null>(null);
  const [pendingTool, setPendingTool] = useState<{ position: Position } | null>(null);
  const [toolUrl, setToolUrl] = useState("");
  const [paletteOpen, setPaletteOpen] = useState(false);

  const rename = useCallback(
    async (id: string, name: string) => {
      try {
        await api.patchNode(id, { name });
        onChanged();
      } catch (e) {
        toastError(e, "Couldn't rename that node.");
        onChanged();
      }
    },
    [api, onChanged],
  );

  const rfNodes: RFNode[] = useMemo(
    () =>
      nodes.map((n) => ({
        id: n.id,
        type: "plate",
        position: dragged[n.id] ?? n.position,
        selected: n.id === selectedNodeId,
        // The minimap sizes its rects from the node objects we pass, not from xyflow's internal
        // measurements, so a node without `measured` is simply absent from it.
        measured: measured[n.id],
        data: {
          node: n,
          takenNames,
          onRename: rename,
          onOpenLog: openTab,
          onAuthenticate: select,
        } satisfies PlateData,
      })),
    [nodes, dragged, measured, selectedNodeId, takenNames, rename, openTab, select],
  );

  const removeWire = useCallback(
    async (from: string, to: string, type: WireType) => {
      try {
        await api.deleteWire(from, to, type);
        onChanged();
      } catch (e) {
        toastError(e, "Couldn't remove that wire.");
      }
    },
    [api, onChanged],
  );

  /** Every wire on the board, by the id its edge and any zip tie use (`from:to:type`). */
  const wireIds = useMemo(() => {
    const ids = new Set<string>();
    for (const n of nodes) {
      for (const w of n.wires ?? []) if (byId.has(w.to)) ids.add(`${n.id}:${w.to}:${w.type}`);
    }
    return ids;
  }, [nodes, byId]);

  // Zip ties are drawing only: they never change a wire, a permission or the engine's board.
  const boardWires = useMemo(() => ({ projectId: boardProjectId, ids: wireIds }), [boardProjectId, wireIds]);
  const zip = useZipTies(projectId, boardWires);
  const lanes = useMemo(() => lanesById(zip.ties), [zip.ties]);
  /** Wires picked (shift/⌘-click) to tie together. */
  const [pickedWires, setPickedWires] = useState<string[]>([]);
  const [selectedTie, setSelectedTie] = useState<string | null>(null);

  // A picked wire that was deleted is no longer pickable.
  useEffect(() => {
    setPickedWires((prev) => {
      const kept = prev.filter((id) => wireIds.has(id));
      return kept.length === prev.length ? prev : kept;
    });
  }, [wireIds]);

  const rfEdges: Edge[] = useMemo(() => {
    const out: Edge[] = [];
    for (const n of nodes) {
      for (const w of n.wires ?? []) {
        const target = byId.get(w.to);
        if (!target) continue;
        const id = `${n.id}:${w.to}:${w.type}`;
        out.push({
          id,
          source: n.id,
          target: w.to,
          type: "wire",
          selected: pickedWires.includes(id),
          data: {
            wireType: w.type,
            injection: isInjection(n.type, target.type, w.type),
            fromName: n.name,
            toName: target.name,
            onRemove: () => removeWire(n.id, w.to, w.type),
            lane: lanes.get(id),
            vaultBadge: vaultWireBadge(vaultWireSource(n.type, target.type, w.type), w),
          } satisfies WireData,
        });
      }
    }
    return out;
  }, [nodes, byId, removeWire, pickedWires, lanes]);

  /** Shift/⌘/Ctrl-click adds or removes a wire from the pick; a plain click picks only it. */
  const onEdgeClick = useCallback((e: ReactMouseEvent, edge: Edge) => {
    setSelectedTie(null);
    setPickedWires((prev) => togglePick(prev, edge.id, e.shiftKey || e.metaKey || e.ctrlKey));
  }, []);

  /** The one picked wire, for the wire inspector. Two or more picked is a zip-tie gesture. */
  const inspected = useMemo(() => {
    if (pickedWires.length !== 1) return null;
    const [fromId, toId, type] = pickedWires[0]!.split(":");
    const from = byId.get(fromId ?? "");
    const to = byId.get(toId ?? "");
    const wire = from?.wires?.find((w) => w.to === toId && w.type === type);
    return from && to && wire ? { from, to, wire } : null;
  }, [byId, pickedWires]);

  const setInject = useCallback(
    async (inject: InjectKey[] | null) => {
      if (!inspected) return;
      await api.patchWire(inspected.from.id, inspected.to.id, inspected.wire.type, inject);
      onChanged();
    },
    [api, inspected, onChanged],
  );

  /** Tie the picked wires where they run today: between their nodes' centres. */
  const tiePicked = useCallback(() => {
    const spans = spansOf(pickedWires, (id) => {
      const n = byId.get(id);
      if (!n) return null;
      const p = dragged[id] ?? n.position;
      const size = measured[id] ?? { width: 190, height: 60 };
      return { x: p.x + size.width / 2, y: p.y + size.height / 2 };
    });
    if (spans.length < 2) return;
    const plan = planTie(spans);
    zip.tie(plan.edges, plan.at, plan.orientation);
    setPickedWires([]);
  }, [byId, dragged, measured, pickedWires, zip]);

  const onNodesChange = useCallback(
    (changes: NodeChange[]) => {
      const positions: Record<string, Position> = {};
      const sizes: Record<string, { width: number; height: number }> = {};
      for (const c of changes) {
        if (c.type === "position" && c.position) positions[c.id] = c.position;
        if (c.type === "select" && c.selected) select(c.id);
        if (c.type === "dimensions" && c.dimensions) sizes[c.id] = c.dimensions;
      }
      if (Object.keys(positions).length) setDragged((prev) => ({ ...prev, ...positions }));
      if (Object.keys(sizes).length) setMeasured((prev) => ({ ...prev, ...sizes }));
    },
    [select],
  );

  const onNodeDragStop = useCallback(
    async (_: unknown, node: RFNode) => {
      const sent = clampPosition(node.position);
      try {
        const saved = await api.patchNode(node.id, { position: sent });
        setDragged((prev) => ({ ...prev, [node.id]: storedPosition(saved, sent) }));
      } catch (e) {
        toastError(e, "Couldn't save that position.");
        setDragged((prev) => dropOverride(prev, node.id));
      } finally {
        onChanged();
      }
    },
    [api, onChanged],
  );

  /** Refuse an illegal pair at the drag, so the popover only ever offers legal wires. */
  const isValidConnection = useCallback(
    (c: Connection | Edge) => {
      const from = byId.get(c.source as string);
      const to = byId.get(c.target as string);
      if (!from || !to || from.id === to.id) return false;
      return canConnect(from, to.type, nodeKinds);
    },
    [byId, nodeKinds],
  );

  const onConnect = useCallback(
    (c: Connection) => {
      const from = byId.get(c.source);
      const to = byId.get(c.target);
      if (!from || !to) return;
      if (from.id === to.id) {
        toast("A node can't wire to itself.", "error");
        return;
      }
      const refusal = connectionRefusal(from, to, nodeKinds);
      if (refusal) {
        toast(refusal, "error");
        return;
      }
      const rect = wrapper.current?.getBoundingClientRect();
      setWireError(null);
      setPendingWire({
        from: from.id,
        to: to.id,
        fromType: from.type,
        toType: to.type,
        at: { x: (rect?.left ?? 0) + 260, y: (rect?.top ?? 0) + 120 },
      });
    },
    [byId, nodeKinds, setPendingWire],
  );

  /** A vault wire drawn here is created in its intended mode (plan §5), never as a full read. */
  const commitWire = useCallback(
    async (type: WireType) => {
      if (!pendingWire) return;
      const { from, to } = pendingWire;
      setWireError(null);
      try {
        const inject = drawnWireInject(byId, from, to, type);
        await api.createWire(from, to, type, inject);
        setPendingWire(null);
        // A vault wire opens in the inspector on the mode it was created with.
        if (inject) {
          setSelectedTie(null);
          setPickedWires([`${from}:${to}:${type}`]);
        }
        onChanged();
      } catch (e) {
        // The engine is the authority. A refusal stays IN the popover rather than in a toast:
        // this is an error the person has to act on — pick a different vault, rename a key — and
        // a toast disappears while they are still reading it.
        const err = e as { code?: string; message?: string };
        setWireError({ code: err.code ?? "", message: err.message || "The engine rejected that wire." });
        onChanged();
      }
    },
    [api, byId, onChanged, pendingWire, setPendingWire],
  );

  const create = useCallback(
    async (type: NodeType, position: Position, config?: Record<string, unknown>) => {
      const input = newNodeInput(type, suggestName(type, takenNames), {
        ...clampPosition(position),
      });
      try {
        const created = await api.createNode(
          config ? { ...input, config: { ...input.config, ...config } } : input,
        );
        onChanged();
        select(created.id);
      } catch (e) {
        toastError(e, `Couldn't place that ${NODE_META[type].label.toLowerCase()}.`);
      }
    },
    [api, onChanged, select, takenNames],
  );

  const place = useCallback(
    (type: NodeType, position: Position) => {
      // A tool with no base URL is not a tool, and the engine refuses one — so ask for it at
      // placement rather than creating something invalid and reporting the engine's 400.
      if (type === "tool") {
        setPendingTool({ position });
        return;
      }
      void create(type, position);
    },
    [create],
  );

  const onDrop = useCallback(
    (e: React.DragEvent) => {
      e.preventDefault();
      const type = e.dataTransfer.getData("application/wheel-node-type") as NodeType;
      if (!type) return;
      void place(type, screenToFlowPosition({ x: e.clientX - 104, y: e.clientY - 28 }));
    },
    [place, screenToFlowPosition],
  );

  const placeCentre = useCallback(
    (type: NodeType) => {
      const rect = wrapper.current?.getBoundingClientRect();
      const vp = getViewport();
      const x = ((rect?.width ?? 800) / 2 - vp.x) / vp.zoom - 104;
      const y = ((rect?.height ?? 600) / 2 - vp.y) / vp.zoom - 28;
      void place(type, { x, y });
    },
    [getViewport, place],
  );

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const el = document.activeElement;
      const typing = Boolean(el && /^(INPUT|TEXTAREA)$/.test(el.tagName));

      // Cmd+K works even while typing — it is how you get out of wherever you are.
      if ((e.key === "k" || e.key === "K") && (e.metaKey || e.ctrlKey)) {
        e.preventDefault();
        setPaletteOpen((open) => !open);
        return;
      }

      // Esc backs out of exactly one thing at a time, innermost first, so it is predictable.
      if (e.key === "Escape") {
        if (paletteOpen) return; // the palette closes itself
        if (pendingWire) {
          setPendingWire(null);
          return;
        }
        if (confirmDelete) {
          setConfirmDelete(null);
          return;
        }
        if (pendingTool) {
          setPendingTool(null);
          setToolUrl("");
          return;
        }
        if (selectedTie) {
          setSelectedTie(null);
          return;
        }
        if (pickedWires.length) {
          setPickedWires([]);
          return;
        }
        if (!typing && selectedNodeId) select(null);
        return;
      }

      if (typing) return;
      if ((e.key !== "Delete" && e.key !== "Backspace") || !selectedNodeId) return;
      const node = byId.get(selectedNodeId);
      if (!node) return;
      e.preventDefault();
      if (node.type === "table" || node.type === "chest" || node.type === "vault") {
        setConfirmDelete(node);
      } else {
        void (async () => {
          try {
            await api.deleteNode(node.id);
            select(null);
            onChanged();
          } catch (err) {
            toastError(err, "Couldn't delete that node.");
          }
        })();
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [
    api,
    byId,
    onChanged,
    select,
    selectedNodeId,
    paletteOpen,
    pendingWire,
    confirmDelete,
    pendingTool,
    setPendingWire,
    selectedTie,
    pickedWires.length,
  ]);

  return (
    <div className="flex min-h-0 flex-1">
      <Palette onPlace={placeCentre} />
      <div ref={wrapper} className="relative min-w-0 flex-1" data-testid="board-canvas">
        <ReactFlow
          nodes={rfNodes}
          edges={rfEdges}
          nodeTypes={nodeTypes}
          edgeTypes={edgeTypes}
          onNodesChange={onNodesChange}
          onNodeDragStop={onNodeDragStop}
          onConnect={onConnect}
          isValidConnection={isValidConnection}
          onEdgeClick={onEdgeClick}
          onPaneClick={() => {
            select(null);
            setPickedWires([]);
            setSelectedTie(null);
          }}
          onDrop={onDrop}
          onDragOver={(e) => {
            e.preventDefault();
            e.dataTransfer.dropEffect = "copy";
          }}
          fitView
          fitViewOptions={{ padding: 0.24, maxZoom: 1 }}
          minZoom={0.2}
          maxZoom={1.8}
          proOptions={{ hideAttribution: true }}
          defaultEdgeOptions={{ type: "wire" }}
          connectionLineStyle={{ stroke: "var(--rule-strong)", strokeWidth: 1.5 }}
        >
          {/* A ruled grid, not dots — the system draws structure with lines. */}
          <Background variant={BackgroundVariant.Lines} gap={40} lineWidth={1} color="var(--grid-dot)" />
          <MiniMap
            pannable
            zoomable
            className="!border !border-rule !bg-[var(--panel-1)]"
            maskColor="color-mix(in srgb, var(--panel-0) 72%, transparent)"
            nodeColor={(n) => {
              const data = n.data as PlateData;
              return NODE_META[data.node.type].tint;
            }}
          />
          <Controls className="!border !border-rule !bg-[var(--panel-1)] [&_button]:!border-rule [&_button]:!bg-[var(--panel-1)] [&_button]:!fill-[var(--ink-dim)]" />
          <ViewportPortal>
            <ZipTieLayer
              ties={zip.ties}
              selectedId={selectedTie}
              toFlow={screenToFlowPosition}
              onSelect={(id) => {
                setSelectedTie(id);
                if (id) setPickedWires([]);
              }}
              onMove={zip.move}
              onReorient={zip.reorient}
              onRemove={zip.remove}
            />
          </ViewportPortal>
        </ReactFlow>

        {pickedWires.length ? (
          <div
            className="plate absolute left-1/2 top-4 z-30 flex -translate-x-1/2 items-center gap-2 px-3 py-1.5"
            data-testid="wire-pick-bar"
          >
            <span className="text-micro text-ink-dim">
              {pickedWires.length === 1
                ? "Shift-click another wire to tie them together."
                : `${pickedWires.length} wires picked.`}
            </span>
            {pickedWires.length >= 2 ? (
              <button
                type="button"
                data-testid="btn-tie-wires"
                className="h-6 rounded-control border border-rule bg-[var(--panel-2)] px-2 text-micro"
                onClick={tiePicked}
              >
                Tie {pickedWires.length} wires
              </button>
            ) : null}
            <button
              type="button"
              className="h-6 rounded-control border border-transparent px-2 text-micro text-ink-dim hover:text-ink"
              onClick={() => setPickedWires([])}
            >
              Clear
            </button>
          </div>
        ) : null}

        {inspected ? (
          <div className="absolute right-4 top-14 z-30">
            <WireInspector
              key={pickedWires[0]}
              from={inspected.from}
              to={inspected.to}
              wire={inspected.wire}
              tier={tier}
              onSetInject={setInject}
              onStopAgent={() => {
                stopCurrentTurn(api.agent(inspected.from.id)).then(
                  (outcome) => {
                    const message = stopOutcomeMessage(outcome);
                    if (message) toast(message);
                    onChanged();
                  },
                  (e: unknown) => toastError(e, "Couldn't stop the current turn."),
                );
              }}
              onWireGone={() => {
                setPickedWires([]);
                onChanged();
              }}
            />
          </div>
        ) : null}

        {pendingWire ? (
          <WirePopover
            pending={pendingWire}
            options={wireTypesFrom(
              byId.get(pendingWire.from) ?? pendingWire.fromType,
              pendingWire.toType,
              nodeKinds,
            )}
            error={wireError}
            onPick={commitWire}
            onCancel={() => {
              setPendingWire(null);
              setWireError(null);
            }}
          />
        ) : null}

        <CommandPalette
          open={paletteOpen}
          onClose={() => setPaletteOpen(false)}
          nodes={nodes}
          onPlace={placeCentre}
          onSelect={(id) => {
            select(id);
            const node = byId.get(id);
            if (node) setCenter(node.position.x + 104, node.position.y + 28, { zoom: 1, duration: 200 });
          }}
        />

        {pendingTool ? (
          <div className="plate absolute left-1/2 top-6 z-40 w-[380px] -translate-x-1/2 p-4" data-testid="tool-base-url-prompt">
            <p className="mb-2 text-meta">
              Where do this tool&apos;s requests go? Every operation is resolved against it.
            </p>
            {/* POST for the same reason as every other form here: a submission that happens
                before React attaches must not be able to put fields in a URL. */}
            <form
              method="post"
              onSubmit={(e) => {
                e.preventDefault();
                const url = toolUrl.trim();
                if (!/^https?:\/\/\S+$/.test(url)) return;
                const at = pendingTool.position;
                setPendingTool(null);
                setToolUrl("");
                void create("tool", at, { base_url: url });
              }}
            >
              <input
                autoFocus
                data-testid="input-tool-base-url"
                className="ident w-full rounded-control border border-rule bg-[var(--panel-0)] px-2.5 py-1.5 text-meta text-ink placeholder:text-ink-faint focus:border-[var(--wire-read)] focus:outline-none"
                placeholder="https://api.example.com"
                value={toolUrl}
                onChange={(e) => setToolUrl(e.target.value)}
              />
              <div className="mt-3 flex justify-end gap-2">
                <button
                  type="button"
                  className="h-7 rounded-control border border-transparent px-2.5 text-micro text-ink-dim hover:text-ink"
                  onClick={() => {
                    setPendingTool(null);
                    setToolUrl("");
                  }}
                >
                  Cancel
                </button>
                <button
                  type="submit"
                  data-testid="btn-place-tool"
                  disabled={!/^https?:\/\/\S+$/.test(toolUrl.trim())}
                  className="h-7 rounded-control border border-rule bg-[var(--panel-2)] px-2.5 text-micro disabled:opacity-40"
                >
                  Place tool
                </button>
              </div>
            </form>
          </div>
        ) : null}

        {confirmDelete ? (
          <div className="plate absolute left-1/2 top-6 z-40 w-[380px] -translate-x-1/2 p-4" data-testid="confirm-delete-node">
            <p className="text-meta">
              Deleting <span className="ident">{confirmDelete.name}</span> drops its data — the{" "}
              {confirmDelete.type === "table" ? "rows" : confirmDelete.type === "chest" ? "files" : "secrets"}{" "}
              go with it.
            </p>
            <div className="mt-3 flex justify-end gap-2">
              <button
                className="h-7 rounded-control border border-transparent px-2.5 text-micro text-ink-dim hover:text-ink"
                onClick={() => setConfirmDelete(null)}
              >
                Keep it
              </button>
              <button
                data-testid="btn-confirm-delete-node"
                className="h-7 rounded-control border px-2.5 text-micro"
                style={{ borderColor: "var(--danger)", color: "var(--danger)" }}
                onClick={async () => {
                  try {
                    await api.deleteNode(confirmDelete.id);
                    select(null);
                    onChanged();
                  } catch (e) {
                    toastError(e, "Couldn't delete that node.");
                  } finally {
                    setConfirmDelete(null);
                  }
                }}
              >
                Delete {confirmDelete.type}
              </button>
            </div>
          </div>
        ) : null}
      </div>
    </div>
  );
}

export function Canvas(props: CanvasProps) {
  return (
    <ReactFlowProvider>
      <CanvasInner {...props} />
    </ReactFlowProvider>
  );
}
