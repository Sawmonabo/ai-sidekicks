import { useCallback, useSyncExternalStore } from "react";

import type { DraftEntry, DraftStore } from "#renderer/store/drafts.js";

/** Only the input needs every edit. Other readers select the value they display. */
export function useComposerDraft<T>(
  draftStore: DraftStore,
  draftKey: string,
  select: (entry: DraftEntry | undefined) => T,
): T {
  const subscribe = useCallback(
    (onDraftChanged: () => void) => draftStore.subscribe(draftKey, onDraftChanged),
    [draftStore, draftKey],
  );
  const read = () => select(draftStore.read(draftKey));
  return useSyncExternalStore(subscribe, read, read);
}
