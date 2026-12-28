import { useEffect, useMemo, useRef, useState } from "react";
import type { ChangeRequestIdentity } from "@ai-sidekicks/contracts/git/hosting";
import type { ChangeRequestSessions } from "@ai-sidekicks/contracts/git/links";
import { START_OF_LOG_POSITION, type SessionId } from "@ai-sidekicks/contracts/session/id";
import { decodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import type {
  SessionSearchCursor,
  SessionSearchHit,
  SessionSearchResponse,
} from "@ai-sidekicks/contracts/session/methods";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { useUntilNextAct } from "#renderer/hooks/useUntilNextAct.js";
import { linkTarget } from "#renderer/lib/change-request.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { sessionRoute } from "#renderer/routing/readers.js";
import { useSearchResults } from "#renderer/services/daemon/session/hooks/useSearchResults.js";
import { openReview } from "#renderer/services/daemon/session/open-changes.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { sessionSearchRequests } from "../../contributions/search.js";
import { useSessionActions } from "../../hooks/useSessionActions.js";

// One keyboard walk at a time. Only the start cursors of pages visited survive a page change.
const PAGE_SIZE = 32;

/** A transcript anchor or the canonical page reached through a saved link. */
export type SearchHit = SessionSearchHit | ChangeRequestIdentity;

/** A fresh search replaces both the page read and any pending jump in the same window. */
export function useSessionSearch(
  bridge: PlatformBridge,
  frameStore: WindowStore,
): SessionSearchState {
  const owner = useOwnerWindow();
  const views = useSessionViews();
  const { sessionStoreRegistry } = useSessionActions();
  const scope = useReadScope(bridge, "session-search");
  const input = useRef<HTMLInputElement>(null);
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [cursors, setCursors] = useState<readonly SessionSearchCursor[]>([]);
  const request = useMemo(() => {
    if (!query.trim()) return;
    const afterCursor = cursors.at(-1);
    return { query, limit: PAGE_SIZE, ...(afterCursor === undefined ? {} : { afterCursor }) };
  }, [query, cursors]);
  const searchResults = useSearchResults(bridge, "session.search", request);
  // A saved link can have no text occurrence. Show the reverse index once, before the
  // ordinary text pages, so a historical mention never counts as a current link.
  const lookup = useMemo(() => {
    if (cursors.length) return;
    const target = linkTarget(query);
    return target ? { target } : undefined;
  }, [cursors, query]);
  const links = useSearchResults(bridge, "git.changeRequest.sessions", lookup);
  const page = searchResults.results;
  const searching = searchResults.searching || links.searching;
  const { value: visitFailure, publish: setVisitFailure } = useSubjectScopedState<
    VisitFailure | undefined
  >(page ?? bridge, undefined, () => undefined);
  const [missing, setMissing] = useState<MissingHit>();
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
    scope.openRound();
    setQuery(text);
    setCursors(pages);
    setVisitFailure(undefined);
    setMissing(undefined);
  }

  function close(): void {
    setOpen(false);
    search("");
  }

  function visit(sessionId: SessionId, hit: SearchHit, beside: boolean): void {
    if (searching) return;
    if (!("cursor" in hit)) {
      close();
      const press = scope.openRound();
      // A leave guard can defer or cancel either move. Only open Review in the
      // window that actually accepted this session, even when it was already open.
      const afterCommit = (destination: WindowStore): void => {
        const { routeWriteCount } = destination.getState();
        const isCurrent = () =>
          press.isCurrent &&
          destination.activeSessionId === sessionId &&
          destination.getState().routeWriteCount === routeWriteCount;
        if (!isCurrent()) return;
        const session = sessionStoreRegistry.open(sessionId);
        void openReview(
          bridge,
          session,
          destination,
          press.signal,
          { request: hit },
          {
            isCurrent,
            restoreFocus: () => destination.focusSelectedView(),
            refresh: () => sessionStoreRegistry.requestRefresh(sessionId, "user-request"),
          },
        ).then((refusal) => {
          if (isCurrent()) destination.reportAct("open Review", refusal, sessionId);
        });
      };
      if (beside) views.openBeside(sessionId, undefined, { afterCommit });
      else frameStore.navigate(sessionRoute(sessionId, undefined), { afterCommit });
      return;
    }
    // Check the exact anchor before leaving the search. A title, group or tag points
    // at the start of the log, where the first row (if any) is its destination.
    const round = scope.openRound();
    const atStart = decodeEventCursor(hit.cursor) === START_OF_LOG_POSITION;
    setVisitFailure(undefined);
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
          setVisitFailure({
            refusal: { ...answer.refusal, detail: refusedActWords("open session", answer.refusal) },
            sessionId,
            hit,
            beside,
          });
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
    matches: links.results && "matches" in links.results ? links.results.matches : undefined,
    searching,
    failure: visitFailure?.refusal ?? links.refusal ?? searchResults.refusal,
    missing: showMissing ? missing : undefined,
    retry: () => {
      input.current?.focus();
      if (visitFailure) visit(visitFailure.sessionId, visitFailure.hit, visitFailure.beside);
      else if (links.refusal) links.retry();
      else if (searchResults.refusal?.code === "session.search.cursorUnresolvable") search(query);
      else searchResults.retry();
    },
    previous: searching || cursors.length === 0 ? undefined : () => turn(cursors.slice(0, -1)),
    next:
      !searching && page?.hasMore === true ? () => turn([...cursors, page.nextCursor]) : undefined,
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
  readonly visit: (sessionId: SessionId, hit: SearchHit, beside: boolean) => void;
  readonly page: SessionSearchResponse | undefined;
  readonly matches: readonly ChangeRequestSessions[] | undefined;
  readonly searching: boolean;
  readonly failure: Refusal | undefined;
  readonly missing: MissingHit | undefined;
  readonly retry: () => void;
  readonly previous: (() => void) | undefined;
  readonly next: (() => void) | undefined;
}

interface VisitFailure {
  readonly refusal: Refusal;
  readonly sessionId: SessionId;
  readonly hit: SessionSearchHit;
  readonly beside: boolean;
}
