import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import type {
  McpRegistrySearchResponse,
  McpRegistryServer,
} from "@ai-sidekicks/contracts/mcp/server";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WindowedListRow } from "#renderer/components/WindowedListRow/WindowedListRow.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useRowWindow } from "#renderer/hooks/useRowWindow.js";
import { useWindowedRovingIndex } from "#renderer/hooks/useWindowedRovingIndex.js";
import type { Clock } from "#renderer/lib/clock.js";
import { refusedActCause } from "#renderer/lib/code-words.js";
import { rootFontSizePx } from "#renderer/lib/root-font-size.js";
import { CONTROLLER_DISPOSAL } from "#renderer/lib/subject-scoped/disposal.js";
import { unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import { useWindowReadTriggers } from "#renderer/store/reads/hooks/useWindowReadTriggers.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import {
  NO_TRIGGERING_EVENT_KINDS,
  type ReadTriggerTarget,
} from "#renderer/store/reads/triggers.js";
import {
  BOUNDED_ENUMERATION_HEIGHT_REM,
  ENUMERATION_ROW_HEIGHT_REM,
} from "#renderer/styles/palette.js";
import type { SearchMcpRegistry } from "../mutation.js";
import { registryRunWords } from "../server-draft.js";

/** One query's pages, with a single active read and the preceding results kept during retries. */
export function RegistryResults(props: {
  readonly query: string;
  readonly searchRegistry: SearchMcpRegistry;
  readonly clock: Clock;
  readonly onPick: (server: McpRegistryServer) => void;
}): ReactNode {
  const { query, searchRegistry, clock, onPick } = props;
  const bridge = usePlatformBridge();
  const [{ earlier, cursor }, setPage] = useState<RegistryPage>({ earlier: [] });
  const { value: read } = useSubjectScopedResource<PushDrivenRead<McpRegistrySearchResponse>>(
    searchRegistry,
    cursor,
    () =>
      new PushDrivenRead<McpRegistrySearchResponse>({
        clock,
        origin: "mcp-registry",
        shouldRetryFailedReads: true,
        read: async (signal) =>
          unwrapDaemonReply(await searchRegistry(cursor ? { query, cursor } : { query }, signal)),
        // A registry page has no live tail. A successful page stays put until the query changes.
        subscribe: () => () => undefined,
      }),
    CONTROLLER_DISPOSAL,
  );
  const triggers = useMemo<ReadTriggerTarget>(
    () => ({
      triggeringEventKinds: NO_TRIGGERING_EVENT_KINDS,
      retryWhenOnline: true,
      setPaused: (paused) => read.setPaused(paused),
      requestRead: (reason) => {
        if (
          read.state.kind === "failed" ||
          (reason === "subscribe" && read.state.kind === "not-loaded")
        )
          read.refresh(reason);
      },
    }),
    [read],
  );
  useWindowReadTriggers(triggers, bridge.transportReconnect);
  const state = usePushDrivenRead(read);
  const servers = useMemo(
    () => (state.kind === "loaded" ? [...earlier, ...state.value.servers] : earlier),
    [earlier, state],
  );
  const next = state.kind === "loaded" ? state.value.nextCursor : undefined;
  const canAdvance = next !== undefined && next !== cursor;
  const pendingMove = useRef<number | undefined>(undefined);
  const ownerWindow = useOwnerWindow();
  const containerRef = useRef<HTMLDivElement | null>(null);
  const scrollbar = useDrawOverlayScrollbar(containerRef);
  const { virtualizer, revealRow } = useRowWindow({
    clock,
    rowCount: servers.length,
    getScrollElement: () => containerRef.current,
    estimateRowHeightPx: () => ENUMERATION_ROW_HEIGHT_REM * rootFontSizePx(ownerWindow.document),
    initialViewportHeightPx: BOUNDED_ENUMERATION_HEIGHT_REM * rootFontSizePx(ownerWindow.document),
    overscanRows: 2,
  });
  const rows = virtualizer.getVirtualItems();
  const { activeIndex, onKeyDown, move } = useWindowedRovingIndex({
    rowCount: servers.length,
    anchorIndex: 0,
    containerRef,
    revealIndex: revealRow,
    windowRevision: rows,
  });
  useEffect(() => {
    const requested = pendingMove.current;
    if (requested === undefined || state.kind !== "loaded") return;
    pendingMove.current = undefined;
    if (
      servers.length > requested &&
      activeIndex === requested - 1 &&
      containerRef.current?.contains(ownerWindow.document.activeElement)
    ) {
      move("next");
    }
  }, [state, servers, activeIndex, move, ownerWindow]);

  const cause = state.kind === "failed" ? refusedActCause(state.refusal) : undefined;
  const isFirstPage = cursor === undefined;
  return (
    <>
      {servers.length > 0 && (
        <div
          className="meridian-mcp__scroller"
          ref={scrollbar}
          onScroll={({ currentTarget }) => {
            const { scrollTop, clientHeight, scrollHeight } = currentTarget;
            if (canAdvance && Math.ceil(scrollTop + clientHeight) >= scrollHeight) {
              setPage({ earlier: servers, cursor: next });
            }
          }}
        >
          <ul
            aria-label="Registry servers"
            className="meridian-mcp__entries meridian-mcp__results"
            style={{ blockSize: virtualizer.getTotalSize() }}
            onKeyDown={(event) => {
              const atEnd = event.key === "ArrowDown" && activeIndex === servers.length - 1;
              pendingMove.current =
                atEnd && (canAdvance || state.kind !== "loaded") ? servers.length : undefined;
              if (atEnd && canAdvance) setPage({ earlier: servers, cursor: next });
              onKeyDown(event);
            }}
          >
            {rows.map((row) => {
              const server = servers[row.index];
              if (!server) return null;
              return (
                <WindowedListRow
                  as="li"
                  key={row.key}
                  rowIndex={row.index}
                  totalRowCount={servers.length}
                  isTabbable={row.index === activeIndex}
                  rowRef={virtualizer.measureElement}
                  style={{ transform: `translateY(${String(row.start)}px)` }}
                >
                  {(target) => (
                    <button
                      {...target}
                      type="button"
                      className="meridian-mcp__entry"
                      onClick={() => onPick(server)}
                    >
                      <span className="meridian-mcp__entry-identity">
                        <span>{server.title ?? server.name}</span>
                        <WireFigure value={server.version} />
                      </span>
                      <span className="meridian-mcp__entry-note meridian-settings-page__aside">
                        {server.description}
                      </span>
                      <span className="meridian-mcp__entry-place meridian-settings-page__aside">
                        {registryRunWords(server)}
                      </span>
                    </button>
                  )}
                </WindowedListRow>
              );
            })}
          </ul>
        </div>
      )}
      {state.kind === "loaded" ? (
        servers.length === 0 && (
          <Nothing kind="empty" placement="block" title="No matching servers" />
        )
      ) : state.kind === "failed" && (isFirstPage || state.retryStanding === "spent") ? (
        <InlineRefusal
          code="mcp-registry"
          detail={
            isFirstPage
              ? cause
                ? `Search failed · ${cause}`
                : "Search failed"
              : "Couldn't load servers"
          }
          isQuiet
          onTryAgain={
            state.retryStanding === "spent" ? () => read.refresh("user-request") : undefined
          }
        />
      ) : (
        <LoadingNotice
          clock={clock}
          placement="block"
          title={isFirstPage ? "Searching…" : "Loading…"}
        />
      )}
    </>
  );
}

interface RegistryPage {
  readonly earlier: readonly McpRegistryServer[];
  readonly cursor?: string;
}
