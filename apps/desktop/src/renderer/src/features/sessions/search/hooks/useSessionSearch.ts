import { useEffect, useRef, useState } from "react";
import { START_OF_LOG_POSITION, type SessionId } from "@ai-sidekicks/contracts/session/id";
import { decodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import type {
  SessionSearchCursor,
  SessionSearchHit,
  SessionSearchResponse,
} from "@ai-sidekicks/contracts/session/methods";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { useUntilNextAct } from "#renderer/hooks/useUntilNextAct.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { sessionRoute } from "#renderer/routing/readers.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { sessionSearchRequests } from "../../contributions/search.js";

// One keyboard walk at a time. Only the start cursors of pages visited survive a page change.
const PAGE_SIZE = 32;

/** A fresh search replaces both the page read and any pending jump in the same window. */
export function useSessionSearch(
  bridge: PlatformBridge,
  frameStore: WindowStore,
): SessionSearchState {
  const owner = useOwnerWindow();
  const views = useSessionViews();
  const scope = useReadScope(bridge, "session-search");
  const input = useRef<HTMLInputElement>(null);
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [cursors, setCursors] = useState<readonly SessionSearchCursor[]>([]);
  const [page, setPage] = useState<SessionSearchResponse>();
  const [failure, setFailure] = useState<Refusal>();
  const [missing, setMissing] = useState<MissingHit>();
  const retryVisit = useRef<(() => void) | undefined>(undefined);
  const attempt = useRef(0);
  const showMissing = useUntilNextAct(missing?.raisedKey);
  useEffect(
    () =>
      sessionSearchRequests.subscribe((target) => {
        if (target !== owner.document) return;
        setOpen(true);
        input.current?.focus();
        input.current?.select();
      }),
    [owner],
  );

  function search(text: string, pages: readonly SessionSearchCursor[] = []): void {
    const round = scope.openRound();
    setQuery(text);
    setCursors(pages);
    setPage(undefined);
    setFailure(undefined);
    setMissing(undefined);
    retryVisit.current = undefined;
    if (text.trim() === "") return;
    const afterCursor = pages.at(-1);
    void callDaemon(
      bridge,
      "session.search",
      { query: text, limit: PAGE_SIZE, ...(afterCursor === undefined ? {} : { afterCursor }) },
      { signal: round.signal },
    ).then((answer) => {
      if (!round.isCurrent) return;
      if (answer.status === "served") setPage(answer.value);
      else setFailure(answer.refusal);
    });
  }

  function close(): void {
    setOpen(false);
    search("");
  }

  // Check the exact anchor before leaving the search. A title, group or tag points at the
  // start of the log, where the first row (if any) is its destination.
  function visit(sessionId: SessionId, hit: SessionSearchHit, beside: boolean): void {
    const round = scope.openRound();
    const atStart = decodeEventCursor(hit.cursor) === START_OF_LOG_POSITION;
    setFailure(undefined);
    void callDaemon(
      bridge,
      "transcript.read",
      {
        sessionId,
        limit: 1,
        ...(atStart ? { afterCursor: hit.cursor } : { aroundCursor: hit.cursor }),
      },
      { signal: round.signal },
    ).then((answer) => {
      if (!round.isCurrent) return;
      if (answer.status === "refused") {
        const { code } = answer.refusal;
        if (code === "session.notFound" || code === "transcript.row.notFound") {
          setMissing({
            hit,
            target: code === "session.notFound" ? "session" : "message",
            raisedKey: String(++attempt.current),
          });
        } else {
          retryVisit.current = () => visit(sessionId, hit, beside);
          setFailure(answer.refusal);
        }
        return;
      }
      const cursor = answer.value.entries[0]?.cursor;
      close();
      if (beside) views.openBeside(sessionId, cursor);
      else frameStore.navigate(sessionRoute(sessionId, cursor));
    });
  }

  function turn(pages: readonly SessionSearchCursor[]): void {
    search(query, pages);
    input.current?.focus();
  }

  return {
    input,
    open,
    close,
    query,
    search,
    visit,
    page,
    failure,
    missing: showMissing ? missing : undefined,
    retry: () => {
      if (retryVisit.current) retryVisit.current();
      else turn(failure?.code === "session.search.cursorUnresolvable" ? [] : cursors);
    },
    previous: cursors.length === 0 ? undefined : () => turn(cursors.slice(0, -1)),
    next: page?.hasMore === true ? () => turn([...cursors, page.nextCursor]) : undefined,
  };
}

interface MissingHit {
  readonly hit: SessionSearchHit;
  readonly target: "message" | "session";
  readonly raisedKey: string;
}

interface SessionSearchState {
  readonly input: React.RefObject<HTMLInputElement | null>;
  readonly open: boolean;
  readonly close: () => void;
  readonly query: string;
  readonly search: (text: string) => void;
  readonly visit: (sessionId: SessionId, hit: SessionSearchHit, beside: boolean) => void;
  readonly page: SessionSearchResponse | undefined;
  readonly failure: Refusal | undefined;
  readonly missing: MissingHit | undefined;
  readonly retry: () => void;
  readonly previous: (() => void) | undefined;
  readonly next: (() => void) | undefined;
}
