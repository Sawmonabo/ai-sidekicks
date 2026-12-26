import { useMemo } from "react";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { preferencesHolder, ReviewHistory } from "../history.js";

const HISTORY = new HeldValueKey<WeakMap<UiStateStore, ReviewHistory>>();

/** Share the session's writer across closes and moves. A replacement store starts a fresh read. */
export function useReviewHistory(
  session: SessionStore | undefined,
  store: UiStateStore,
): ReviewHistory | undefined {
  const subject = useMemo(() => ({ store, session }), [store, session]);
  const { value } = useSubjectRead<ReviewHistory, ReviewHistory | undefined>(
    subject,
    undefined,
    () => {
      if (!session) return;
      const owners = session.heldValues.valueOf(
        HISTORY,
        () => new WeakMap<UiStateStore, ReviewHistory>(),
      );
      let owner = owners.get(store);
      if (!owner) {
        owner = new ReviewHistory(store, session.sessionId);
        owners.set(store, owner);
      }
      return Promise.all([owner.open(), preferencesHolder.acquire(store).hydrate()]).then(
        ([opened]) => opened,
      );
    },
    { unsettled: () => undefined, settled: (history) => history },
  );
  return value;
}
