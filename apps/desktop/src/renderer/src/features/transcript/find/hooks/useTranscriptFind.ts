import { useCallback, useDeferredValue, useEffect, useMemo, useRef, useState } from "react";
import { TRANSCRIPT_SEARCH_EVENTS } from "@ai-sidekicks/contracts/transcript/search";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { FindStepDirection } from "#renderer/lib/find.js";
import type { ReadRound } from "#renderer/lib/reads/scope.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { CHILD_RUN_LIFECYCLE_EVENTS } from "#renderer/services/daemon/child-run-links.js";
import { searchTranscript } from "#renderer/services/daemon/transcript/search.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { SessionRefreshTriggers } from "#renderer/store/reads/session-refresh-triggers.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import type { SystemMessageReading } from "../../system-messages/classifier.js";
import { FindMatchList, stepFindMatch, type FindMatch } from "../matcher.js";
import { selectedIndex, walkToMatch, type FindWalk } from "../walk.js";

const HELD_QUERY = new HeldValueKey<{ query: string }>();
const SEARCH_CHANGES = [...TRANSCRIPT_SEARCH_EVENTS, ...CHILD_RUN_LIFECYCLE_EVENTS];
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
  const [findMatchList] = useState(() => new FindMatchList());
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
  const settled = useDeferredValue(search);
  const needsIndex = indexed && search.trim() !== "";
  const scope = useReadScope(sessionStore, search);
  const [answer, setAnswer] = useState<{
    query: string;
    walk: FindWalk;
    total: number;
    index: number;
  }>();
  const stepping = useRef<ReadRound | undefined>(undefined);
  const recount = useRef(false);
  const [refusal, setRefusal] = useState<Refusal>();
  const walk = answer?.query === search ? answer.walk : EMPTY;
  const selected = walk.selected;

  // A child feed has only its own rows. In the session the index owns a kind even while loaded.
  const held = useMemo(
    () =>
      search.trim() === ""
        ? NO_ROWS
        : indexed
          ? rows.filter((row) => !indexedRows.has(row.type) && systemMessageByRowId.has(row.id))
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
    async (step?: FindStepDirection): Promise<void> => {
      const round = scope.openRound();
      if (step !== undefined) stepping.current = round;
      else recount.current = false;
      const { walk, index, total } = latest.current;
      const selected = walk.selected;
      const direction = step ?? "next";
      const ask = (position?: number) =>
        searchTranscript(bridge, sessionStore.sessionId, search, direction, position, round.signal);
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
        query: search,
        walk: result,
        total: count + latest.current.local.totalMatchCount,
        index: selectedIndex(result, latest.current.local),
      });
    },
    [bridge, latest, scope, search, sessionStore],
  );

  const refresh = useCallback(() => {
    if (!needsIndex) return;
    // A row arriving during a keypress must not replace the step with a refresh of the old row.
    if (stepping.current?.isCurrent) recount.current = true;
    else void read();
  }, [needsIndex, read]);
  useEffect(() => {
    if (recount.current) refresh();
  }, [answer, refresh]);
  useEffect(() => {
    if (!needsIndex || settled !== search) return;
    const triggers = new SessionRefreshTriggers({
      sessionStore,
      ownerWindow,
      target: { triggeringEventKinds: new Set(SEARCH_CHANGES), requestRead: refresh },
    });
    triggers.start();
    refresh();
    return () => triggers.dispose();
  }, [sessionStore, ownerWindow, needsIndex, search, settled, refresh]);

  const step = useCallback(
    (direction: FindStepDirection) => {
      if (!isOpen) return;
      if (needsIndex) {
        void read(direction);
        return;
      }
      const { local, walk } = latest.current;
      const move = stepFindMatch(local, walk.selected, direction);
      setAnswer({
        query: search,
        total: local.totalMatchCount,
        index: move?.index ?? -1,
        walk: move === undefined ? EMPTY : { ...EMPTY, selected: { ...move.match }, isLocal: true },
      });
    },
    [isOpen, needsIndex, read, latest, search],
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

  const previous = needsIndex && answer?.query !== search ? answer : undefined;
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
    hasAnswer: !needsIndex || answer !== undefined,
  };
}
