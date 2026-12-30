"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import Link from "next/link";
import { use, useCallback, useEffect, useMemo, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { engineApi, projects as projectApi } from "@/lib/api";
import { connectEvents } from "@/lib/events";
import { useBoardStore } from "@/store/board";
import { Canvas } from "@/components/board/canvas";
import { Inspector } from "@/components/inspector";
import { AgentDrawer } from "@/components/drawer/agent-drawer";
import { BuilderSession } from "@/components/builder/builder-session";
import { MembersPanel } from "@/components/members/members-panel";
import { StatusBar } from "@/components/board/status-bar";
import { Header } from "@/components/header";
import { Button, Empty, Skeleton } from "@/components/ui";
import { toast, toastError } from "@/components/ui/toast";
import type { ConnectionStatus } from "@/lib/events";

const CONNECTION_LABEL: Record<ConnectionStatus, { text: string; color: string }> = {
  connecting: { text: "Connecting", color: "var(--wire-write)" },
  open: { text: "Live", color: "var(--live)" },
  reconnecting: { text: "Reconnecting", color: "var(--wire-write)" },
  closed: { text: "Offline", color: "var(--danger)" },
};

export default function BoardPage({ params }: { params: Promise<{ projectId: string }> }) {
  const { projectId } = use(params);
  const qc = useQueryClient();
  const api = useMemo(() => engineApi(projectId), [projectId]);

  const selectedNodeId = useBoardStore((s) => s.selectedNodeId);
  const connection = useBoardStore((s) => s.connection);
  const setConnection = useBoardStore((s) => s.setConnection);
  const applyEvents = useBoardStore((s) => s.applyEvents);
  const reset = useBoardStore((s) => s.reset);

  useEffect(() => () => reset(), [projectId, reset]);

  const project = useQuery({
    queryKey: ["project", projectId],
    queryFn: () => projectApi.get(projectId),
    refetchInterval: (q) => (q.state.data?.status === "starting" ? 1200 : false),
  });

  const running = project.data?.status === "running";

  const board = useQuery({
    queryKey: ["board", projectId],
    queryFn: () => api.board(),
    enabled: running,
  });

  // Which extension kinds this engine can run. Until it loads (or if it fails) the canvas gets
  // none, so wiring from an extension node stays refused rather than offered and 400'd.
  const engineInfo = useQuery({
    queryKey: ["engine-info", projectId],
    queryFn: () => api.info(),
    enabled: running,
    staleTime: 5 * 60_000,
  });

  const refetchBoard = useCallback(() => {
    void qc.invalidateQueries({ queryKey: ["board", projectId] });
  }, [qc, projectId]);

  // The WS carries no replay (docs/API.md § "Reconnecting"): a lagged or resynced socket means
  // the board query above is stale, and separately, every open drawer tab's log has a gap the
  // socket cannot backfill. `since` is the last seq we already hold per tab, so this asks the
  // engine for exactly the gap rather than re-seeding from zero.
  const replayOpenLogs = useCallback(() => {
    const { drawerTabs, logs, appendLog } = useBoardStore.getState();
    for (const id of drawerTabs) {
      const held = logs[id];
      if (!held?.length) continue; // never backfilled yet; the drawer's own seed effect covers it
      const since = held[held.length - 1]!.seq;
      void api
        .agent(id)
        .log({ since })
        .then((r) => appendLog(id, r.lines))
        .catch(() => {
          // Best-effort: this tab's log stays stale until the next lagged/resync tick.
        });
    }
  }, [api]);

  // One socket per open board. State ticks refresh the board; the rest lands in the store.
  useEffect(() => {
    if (!running) return;
    return connectEvents(projectId, {
      onStatus: setConnection,
      onResync: () => {
        refetchBoard();
        replayOpenLogs();
      },
      onBatch: (events) => {
        const { stateChanged, boardChanged, lagged } = applyEvents(events);
        if (stateChanged || boardChanged) refetchBoard();
        // The engine dropped frames rather than let this tab stall its delivery loop. The socket
        // is healthy and what we hold is stale, so say so plainly instead of leaving someone to
        // wonder why the board went quiet.
        if (lagged) {
          toast("Reconnected to a busy board — refreshing what you can see.");
          replayOpenLogs();
        }
      },
    });
  }, [projectId, running, applyEvents, refetchBoard, replayOpenLogs, setConnection]);

  const nodes = useMemo(() => board.data?.nodes ?? [], [board.data]);
  /**
   * A new project lands in a conversation rather than an empty grid: an empty board is the moment
   * someone most needs help, and the least useful thing to show them is a blank canvas. They can
   * still dismiss it and place nodes by hand.
   */
  const [skipBuilder, setSkipBuilder] = useState(false);
  const [improving, setImproving] = useState(false);
  const [membersOpen, setMembersOpen] = useState(false);
  const builderForEmptyBoard = nodes.length === 0 && !skipBuilder;
  // What the builder is shown and what an improve proposal is read against.
  const known = useMemo(
    () => nodes.map((n) => ({ id: n.id, name: n.name, type: n.type })),
    [nodes],
  );

  /** Agents worth stopping: anything holding a process. Parked and stopped already cost nothing. */
  const parkable = nodes.filter(
    (n) => n.type === "agent" && ["running", "idle", "starting"].includes(n.state?.status ?? ""),
  );
  const [parking, setParking] = useState(false);

  const parkAll = async () => {
    setParking(true);
    const results = await Promise.allSettled(parkable.map((n) => api.agent(n.id).stop()));
    setParking(false);
    refetchBoard();
    const failed = results.filter((r) => r.status === "rejected").length;
    if (failed) toastError(new Error(`${failed} of ${parkable.length} would not stop.`));
    else toast(`Parked ${parkable.length}. They resume where they stopped.`);
  };

  /** Board-as-code, §3e: what you drew, as the JSON it already is. */
  const exportBoard = () => {
    if (!board.data) return;
    const blob = new Blob([JSON.stringify(board.data, null, 2)], { type: "application/json" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `${project.data?.name ?? projectId}.board.json`;
    a.click();
    URL.revokeObjectURL(url);
  };

  const selected = nodes.find((n) => n.id === selectedNodeId) ?? null;
  const conn = CONNECTION_LABEL[connection];

  return (
    <div className="flex h-screen flex-col overflow-hidden">
      <Header>
        <div className="flex items-center gap-3">
          <Link href="/app" className="text-micro text-ink-faint hover:text-ink" data-testid="link-projects">
            Projects
          </Link>
          <span className="text-ink-faint">/</span>
          <span className="text-meta font-medium" data-testid="board-project-name">
            {project.data?.name ?? "…"}
          </span>
          {running ? (
            <span
              data-testid="conn-indicator"
              data-state={connection}
              className="inline-flex items-center gap-1.5 text-micro"
              style={{ color: conn.color }}
            >
              <span className="h-1.5 w-1.5 rounded-full" style={{ background: conn.color }} />
              {conn.text}
            </span>
          ) : null}

          <span className="flex-1" />
          {/* Membership is worth seeing even on a stopped project — it is about who can reach it,
              not what it is doing right now. */}
          <Button size="sm" data-testid="btn-open-members" onClick={() => setMembersOpen(true)}>
            Members
          </Button>

          {running ? (
            <>
              {/* The mockup's top-bar actions. Export is a real thing you can do with what the
                  board already returns; parking every agent at once is the one bulk action worth
                  having, because the reason you want it is a bill. */}
              {nodes.length ? (
                <Button
                  size="sm"
                  data-testid="btn-improve-with-builder"
                  onClick={() => setImproving((open) => !open)}
                >
                  {improving ? "Close the builder" : "Improve with the builder"}
                </Button>
              ) : null}
              <Button
                size="sm"
                data-testid="btn-export-board"
                onClick={() => exportBoard()}
              >
                Export JSON
              </Button>
              <Button
                size="sm"
                data-testid="btn-park-all"
                disabled={parkable.length === 0 || parking}
                onClick={parkAll}
              >
                {parking ? "Parking…" : `Park all${parkable.length ? ` (${parkable.length})` : ""}`}
              </Button>
            </>
          ) : null}
        </div>
      </Header>

      {project.isPending ? (
        <div className="flex flex-1 gap-px p-px">
          <Skeleton className="w-[172px]" />
          <Skeleton className="flex-1" />
          <Skeleton className="w-[360px]" />
        </div>
      ) : project.error ? (
        <div className="p-8">
          <Empty title="Can't open this project" body={(project.error as Error).message} />
        </div>
      ) : !running ? (
        <div className="flex flex-1 items-center justify-center p-8">
          <Empty
            title={project.data?.status === "starting" ? "Container starting" : "This project is stopped"}
            body={
              project.data?.status === "starting"
                ? "The container is coming up. The board appears as soon as the engine answers."
                : "The board lives inside the project's container. Start it to place nodes, wire them together and run agents."
            }
            action={
              project.data?.status === "starting" ? null : (
                <Button
                  tone="primary"
                  data-testid="btn-start-project"
                  onClick={async () => {
                    try {
                      await projectApi.start(projectId);
                      void qc.invalidateQueries({ queryKey: ["project", projectId] });
                    } catch (e) {
                      toastError(e, "Couldn't start the container.");
                    }
                  }}
                >
                  Start the project
                </Button>
              )
            }
          />
        </div>
      ) : board.isPending ? (
        <div className="flex flex-1 gap-px p-px">
          <Skeleton className="w-[172px]" />
          <Skeleton className="flex-1" />
          <Skeleton className="w-[360px]" />
        </div>
      ) : board.error ? (
        <div className="p-8">
          <Empty
            title="The engine isn't answering"
            body={(board.error as Error).message}
            action={<Button onClick={refetchBoard}>Try again</Button>}
          />
        </div>
      ) : (
        <>
          <div className="flex min-h-0 flex-1">
            {builderForEmptyBoard ? (
              <div className="flex min-h-0 flex-1 flex-col border-r border-rule">
                <div className="flex items-center justify-between border-b border-rule px-4 py-2">
                  <span className="text-meta text-ink">Let&apos;s build your workflow</span>
                  <Button size="sm" tone="ghost" data-testid="btn-skip-builder" onClick={() => setSkipBuilder(true)}>
                    Start with an empty board
                  </Button>
                </div>
                <BuilderSession projectId={projectId} mode="new" known={known} onApplied={refetchBoard} />
              </div>
            ) : (
              <Canvas
                key={projectId}
                nodes={nodes}
                api={api}
                onChanged={refetchBoard}
                projectId={projectId}
                boardProjectId={board.data?.project.id ?? null}
                tier={project.data?.tier}
                nodeKinds={engineInfo.data?.node_kinds}
              />
            )}
            {improving && nodes.length ? (
              <div className="flex w-[420px] min-h-0 shrink-0 flex-col border-l border-rule" data-testid="builder-improve">
                <BuilderSession projectId={projectId} mode="improve" known={known} onApplied={refetchBoard} />
              </div>
            ) : null}
            <Inspector
              node={selected}
              nodes={nodes}
              project={project.data}
              api={api}
              projectId={projectId}
              onChanged={refetchBoard}
            />
          </div>
          <StatusBar nodes={nodes} />
          <AgentDrawer nodes={nodes} api={api} projectId={projectId} tier={project.data?.tier} />
        </>
      )}
      <MembersPanel
        open={membersOpen}
        onClose={() => setMembersOpen(false)}
        projectId={projectId}
        tier={project.data?.tier}
      />
    </div>
  );
}
