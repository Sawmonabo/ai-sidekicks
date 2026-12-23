import { useEffect, useRef, useSyncExternalStore } from "react";

import { markdownWorker } from "#renderer/components/Markdown/worker/connection.js";
import type { PageModuleState } from "#renderer/components/Markdown/worker/page-module-load.js";

/** Re-rank on arrival. Retry a failed load on the next opening or edit, once per opening. */
export function useFuzzyMatcher(query: string, open = true): PageModuleState {
  const state = useSyncExternalStore(markdownWorker.fuzzyMatcher.subscribe, readMatcherState);
  const retried = useRef(false);
  useEffect(() => {
    if (!open) {
      retried.current = false;
    } else if (!retried.current && readMatcherState() === "failed") {
      retried.current = true;
      markdownWorker.wantFuzzyMatcher();
    }
  }, [open, query]);
  return state;
}

function readMatcherState(): PageModuleState {
  return markdownWorker.fuzzyMatcher.state;
}
