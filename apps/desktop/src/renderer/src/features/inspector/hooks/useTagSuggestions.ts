import { useMemo } from "react";
import { foldName } from "@ai-sidekicks/contracts/name-fold";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { Tag } from "@ai-sidekicks/contracts/tag";
import { sessionContextFeed } from "#renderer/services/daemon/session/context-reading.js";
import { tagsInUse } from "#renderer/services/daemon/session/tags.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  useWindowTriggeredRead,
  type WindowTriggeredReadHold,
} from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Only the open picker follows suggestions. Filter locally as the person types. */
export function useTagSuggestions(
  session: SessionStore,
  sessionId: SessionId,
  tags: readonly Tag[],
  query: string,
  open: boolean,
): WindowTriggeredReadHold<Tag[]> & { readonly suggestions: Tag[] } {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const { state, read } = useWindowTriggeredRead<Tag[]>(
    bridge.transportReconnect,
    session,
    open ? sessionId : undefined,
    () =>
      open
        ? new PushDrivenRead({
            clock,
            origin: "inspector-tags",
            shouldRetryFailedReads: true,
            read: (signal) => tagsInUse(bridge, signal),
            subscribe: (refresh) => {
              const feed = sessionContextFeed(bridge, session, sessionId);
              let previous = feed.state?.tags;
              return feed.watch(() => {
                const current = feed.state?.tags;
                if (previous !== current) {
                  previous = current;
                  refresh();
                }
              });
            },
          })
        : undefined,
  );
  const available = useMemo(() => {
    if (state.kind !== "loaded") return [];
    const used = new Set(tags.map(foldName));
    return state.value
      .map((tag) => ({ tag, key: foldName(tag) }))
      .filter(({ key }) => !used.has(key));
  }, [state, tags]);
  const suggestions = useMemo(() => {
    const prefix = foldName(query);
    return available.filter(({ key }) => key.startsWith(prefix)).map(({ tag }) => tag);
  }, [available, query]);
  return { suggestions, state, read };
}
