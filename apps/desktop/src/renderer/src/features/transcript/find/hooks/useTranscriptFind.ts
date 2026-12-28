import { useCallback, useLayoutEffect, useEffect, useMemo, useRef, useState } from "react";
import { TRANSCRIPT_SEARCH_EVENTS } from "@ai-sidekicks/contracts/transcript/search";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { FindStepDirection } from "#renderer/lib/find.js";
import { RefreshScheduler, type RefreshReason } from "#renderer/lib/reads/refresh/scheduler.js";
import type { ReadRound, ReadScope } from "#renderer/lib/reads/scope.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { CHILD_RUN_LIFECYCLE_EVENTS } from "#renderer/services/daemon/child-run-links.js";
import { readSearch } from "#renderer/services/daemon/session/search.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { lastSessionListing } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { searchTranscript } from "#renderer/services/daemon/transcript/search.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { SessionRefreshTriggers } from "#renderer/store/reads/session-refresh-triggers.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import type { SystemMessageReading } from "../../system-messages/classifier.js";
import { isExternalEvent } from "../../window/session-tools.js";
import { FindMatchList, stepFindMatch, type FindMatch } from "../matcher.js";
import { selectedIndex, walkToMatch, type FindWalk } from "../walk.js";

const HELD_QUERY = new HeldValueKey<{ query: string }>();
const SEARCH_CHANGES = [
  ...TRANSCRIPT_SEARCH_EVENTS,
  ...CHILD_RUN_LIFECYCLE_EVENTS,
  "agent.toolCall.backgrounded",
] as const;
const EMPTY: FindWalk = { before: 0, total: 0 };
const NO_ROWS: readonly ProjectedTranscriptRow[] = [];

/** The find field, the last settled count and the selected row to reveal on a step. */
export interface TranscriptFindState {
  readonly isOpen: boolean;
  readonly query: string;
  readonly result: { readonly query: string; readonly totalMatchCount: number };
  readonly isLocal: boolean;
  readonly selected: FindMatch | undefined;
  readonly currentMatchIndex: number;
  readonly setQuery: (query: string) => void;
  readonly open: () => void;
  readonly openRequestCount: number;
  readonly close: () => void;
  readonly step: (direction: FindStepDirection) => void;
  readonly refresh: () => void;
  readonly refusal: Refusal | undefined;
  readonly hasAnswer: boolean;
}

/** Whole-session search, merged in log order with messages composed only in this window. */
export function useTranscriptFind(inputs: {
  readonly sessionStore: SessionStore;
  readonly indexed: boolean;
  readonly rows: readonly ProjectedTranscriptRow[];
  readonly systemMessageByRowId: ReadonlyMap<string, SystemMessageReading>;
  readonly openedSummaryRowIds: ReadonlySet<string>;
}): TranscriptFindState {
  const { sessionStore, indexed, rows, systemMessageByRowId, openedSummaryRowIds } = inputs;
  const ownerWindow = useOwnerWindow();
  const bridge = usePlatformBridge();
  const [indexedRows] = useState(() => new Set<string>(TRANSCRIPT_SEARCH_EVENTS));
  const [isOpen, setIsOpen] = useState(false);
  const [openRequestCount, setOpenRequestCount] = useState(0);
  const saved = sessionStore.heldValues.valueOf(HELD_QUERY, () => ({ query: "" }));
  const [query, setQueryValue] = useState(saved.query);
  const setQuery = useCallback(
    (value: string) => {
      saved.query = value;
      setQueryValue(value);
      setRefusal(undefined);
    },
    [saved],
  );
  const search = isOpen ? query : "";
  const clockLocale = useClockLocale();
  const directory = useSessionDirectory(sessionDirectoryFeedFor(bridge), search.trim() !== "");
  // A sender can be renamed outside this session. Ignore unrelated activity updates.
  const titles = useMemo(
    () =>
      structuralKey(
        lastSessionListing(directory)?.sessions.flatMap((entry) => [
          entry.sessionId,
          sessionDisplayTitleOf(entry).text,
        ]) ?? [],
      ),
    [directory],
  );
  const findMatchList = useMemo(
    () => new FindMatchList({ directory, clockLocale }),
    [directory, clockLocale],
  );
  const clock = useBridgeClock();
  const needsIndex = indexed && search.trim() !== "";
  const subject = useMemo(
    () => ({ bridge, sessionStore, indexed }),
    [bridge, sessionStore, indexed],
  );
  const scope = useReadScope(subject, search);
  const scheduled = useRef<RefreshScheduler | undefined>(undefined);
  const [answer, setAnswer] = useState<{
    scope: ReadScope;
    walk: FindWalk;
    total: number;
    index: number;
  }>();
  const stepping = useRef<ReadRound | undefined>(undefined);
  const recount = useRef(false);
  const [refusal, setRefusal] = useState<Refusal>();
  const walk = answer?.scope === scope ? answer.walk : EMPTY;
  const selected = walk.selected;

  // The index owns visible deliveries even while loaded. A temporary queue,
  // external event or unpaired update remains part of this window's own reading.
  const held = useMemo(
    () =>
      search.trim() === ""
        ? NO_ROWS
        : indexed
          ? rows.filter((row) => {
              if (row.type !== "session.tool.updated")
                return !indexedRows.has(row.type) && systemMessageByRowId.has(row.id);
              const { waiting, message } = row.sessionTool ?? {};
              return Boolean(
                waiting ||
                (message &&
                  message.sourceSessionId !== row.sessionId &&
                  (isExternalEvent(message) ||
                    message.toolCallId !== undefined ||
                    message.targetSessionId !== row.sessionId)),
              );
            })
          : rows,
    [search, indexed, indexedRows, rows, systemMessageByRowId],
  );
  const local = useMemo(
    () => findMatchList.resultOf(held, search, systemMessageByRowId, openedSummaryRowIds, selected),
    [findMatchList, held, search, systemMessageByRowId, openedSummaryRowIds, selected],
  );
  const index = selectedIndex(walk, local);
  const total = walk.total + local.totalMatchCount;
  const latest = useLatestRef({ walk, local, index, total });

  const read = useCallback(
    async (round: ReadRound, step?: FindStepDirection): Promise<void> => {
      if (step !== undefined) stepping.current = round;
      else recount.current = false;
      const { walk, index, total } = latest.current;
      const selected = walk.selected;
      const direction = step ?? "next";
      const ask = (position?: number) =>
        readSearch(clock, round.signal, () =>
          searchTranscript(
            bridge,
            sessionStore.sessionId,
            search,
            direction,
            position,
            round.signal,
          ),
        );
      const wraps = step === "next" ? index === total - 1 : step === "previous" && index === 0;
      const start = wraps ? undefined : selected;
      // A recount reads the entire count first. Its first hit also serves as the wrap target.
      const first = await ask(step === undefined ? undefined : start?.sequence);
      if (!round.isCurrent) return;
      if (step !== undefined) stepping.current = undefined;
      if (first.status === "refused") {
        setRefusal(first.refusal);
        return;
      }
      const count = step === undefined || start === undefined ? first.value.matchCount : walk.total;
      let next: FindWalk | undefined;
      if (step === undefined && selected !== undefined) {
        const from = await ask(selected.sequence - 1);
        if (!round.isCurrent) return;
        if (from.status === "refused") {
          setRefusal(from.refusal);
          return;
        }
        next =
          walkToMatch(count, from.value, latest.current.local, selected, direction, true) ??
          walkToMatch(count, first.value, latest.current.local, undefined, direction, false);
        // Do not scroll back to an unchanged match when a new message arrives.
        if (next?.selected?.rowId === selected.rowId) next = { ...next, selected };
      } else if (step !== undefined) {
        next = walkToMatch(count, first.value, latest.current.local, start, direction, false);
      }
      setRefusal(undefined);
      const result = next ?? { total: count, before: 0 };
      setAnswer({
        scope,
        walk: result,
        total: count + latest.current.local.totalMatchCount,
        index: selectedIndex(result, latest.current.local),
      });
    },
    [bridge, clock, latest, scope, search, sessionStore],
  );

  const requestRead = useCallback(
    (reason: RefreshReason) => {
      if (!needsIndex) return;
      // A row arriving during a keypress must not replace the step with a refresh of the old row.
      if (stepping.current?.isCurrent) {
        recount.current = true;
        return;
      }
      scheduled.current ??= new RefreshScheduler({
        clock,
        perform: (_reasons, round) => read(round),
      });
      scheduled.current.request(reason);
    },
    [clock, needsIndex, read],
  );
  const refresh = useCallback(() => requestRead("user-request"), [requestRead]);
  const previousTitles = useRef(titles);
  useEffect(() => {
    if (previousTitles.current !== titles) requestRead("terminal-event");
    previousTitles.current = titles;
  }, [titles, requestRead]);
  useEffect(() => {
    if (recount.current) requestRead("terminal-event");
  }, [answer, refusal, requestRead]);
  useLayoutEffect(() => {
    if (!needsIndex) return;
    const triggers = new SessionRefreshTriggers({
      sessionStore,
      ownerWindow,
      target: { triggeringEventKinds: new Set(SEARCH_CHANGES), requestRead },
    });
    triggers.start();
    requestRead("subscribe");
    return () => {
      triggers.dispose();
      scheduled.current?.dispose();
      scheduled.current = undefined;
      // A step bypasses the scheduler. Retire it before the new query's first recount.
      if (stepping.current?.isCurrent) scope.openRound();
      stepping.current = undefined;
      recount.current = false;
    };
  }, [sessionStore, ownerWindow, needsIndex, scope, requestRead]);

  const step = useCallback(
    (direction: FindStepDirection) => {
      if (!isOpen) return;
      if (needsIndex) {
        // A step counts a new query itself. On an existing selection preserve any pending recount.
        if (scheduled.current?.isArmed && latest.current.walk.selected) recount.current = true;
        scheduled.current?.dispose();
        scheduled.current = undefined;
        void read(scope.openRound(), direction);
        return;
      }
      const { local, walk } = latest.current;
      const move = stepFindMatch(local, walk.selected, direction);
      setAnswer({
        scope,
        total: local.totalMatchCount,
        index: move?.index ?? -1,
        walk: move === undefined ? EMPTY : { ...EMPTY, selected: { ...move.match }, isLocal: true },
      });
    },
    [isOpen, needsIndex, read, latest, scope],
  );
  useEffect(() => {
    if (walk.isLocal && !local.matches.some((match) => match.rowId === selected?.rowId)) {
      if (needsIndex) refresh();
      else step("next");
    }
  }, [walk, selected, local, needsIndex, refresh, step]);

  const open = useCallback(() => {
    setIsOpen(true);
    setOpenRequestCount((count) => count + 1);
  }, []);
  const close = useCallback(() => {
    setIsOpen(false);
    setAnswer(undefined);
    setRefusal(undefined);
  }, []);

  const previous = needsIndex && answer?.scope !== scope && !refusal ? answer : undefined;
  return {
    isOpen,
    query,
    result: {
      query: search.trim() === "" ? "" : search,
      totalMatchCount: previous?.total ?? total,
    },
    isLocal: walk.isLocal === true,
    selected,
    currentMatchIndex: previous?.index ?? index,
    setQuery,
    open,
    openRequestCount,
    close,
    step,
    refresh,
    refusal: needsIndex ? refusal : undefined,
    hasAnswer: !needsIndex || (answer !== undefined && (answer.scope === scope || !refusal)),
  };
}
