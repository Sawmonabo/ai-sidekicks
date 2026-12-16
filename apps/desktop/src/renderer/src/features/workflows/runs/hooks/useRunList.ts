import { useEffect, useMemo, useRef, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import type { PushDrivenRead, PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { createRunListRead, type WorkflowReadSources } from "../../reading.js";
import type { RunFilters } from "../filters.js";
import type { RunListAnswer, RunListAsk } from "../list-pages.js";

/** Keep the visible rows while reading older runs or replacing a filtered list. */
export function useRunList(
  sources: WorkflowReadSources,
  filters: RunFilters,
  sessionId?: SessionId,
): RunListHold {
  const [pagesAsked, setPagesAsked] = useState({ filters, pageCount: 1 });
  const pageCount = pagesAsked.filters === filters ? pagesAsked.pageCount : 1;
  const listAsk = useMemo(() => ({ filters, pageCount }), [filters, pageCount]);
  const listAskRef = useRef(listAsk);
  const { read: listRead, state: listState } = useWindowTriggeredRead(
    sources.bridge.transportReconnect,
    sources,
    sessionId,
    () => createRunListRead(sources, () => listAskRef.current, sessionId),
  );
  useEffect(() => {
    if (listAskRef.current !== listAsk) {
      listAskRef.current = listAsk;
      listRead.refresh("user-request");
    }
  }, [listAsk, listRead]);
  return {
    listAsk,
    listRead,
    listState,
    loadEarlier: () => setPagesAsked({ filters, pageCount: pageCount + 1 }),
  };
}

interface RunListHold {
  readonly listAsk: RunListAsk;
  readonly listRead: PushDrivenRead<RunListAnswer>;
  readonly listState: PushDrivenReadState<RunListAnswer>;
  readonly loadEarlier: () => void;
}
