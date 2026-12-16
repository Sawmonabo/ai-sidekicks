// A send that fails after the feed's first read settled is said through the window's one
// announcer: the failed line's words when a send of this window fails or its line's words change,
// and a waiting row whose delivery fails as its row reads, `Not delivered` and then its reason
// line where it has one; a retry's item is a new item, so a repeat block is said again. The rows
// are drawn and drawn again as the reader scrolls, so the feed says each failure once, as it
// arrives; what already stood when the feed mounted, or when the queue was first read, is reached
// by browsing.

import { useEffect, useRef, useSyncExternalStore } from "react";

import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { NOT_DELIVERED_WORDS } from "#renderer/lib/not-delivered-words.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { drawsWaitingRow } from "../item-words.js";
import type { QueueFeed } from "../reading.js";
import { notDeliveredReasonLine } from "../waiting-rows.js";

/** Says each send failure that arrives while the feed is mounted, once. */
export function useAnnounceSendFailures(sessionStore: SessionStore, queue: QueueFeed): void {
  const announce = useAnnounce();
  const { sentMessages } = sessionStore;
  const entries = useSyncExternalStore(sentMessages.subscribe, sentMessages.snapshot);
  // Each failed line's words as last said or found standing, by its send's key.
  const lineWords = useRef<Map<string, string> | undefined>(undefined);
  useEffect(() => {
    const isFirstRead = lineWords.current === undefined;
    const held = (lineWords.current ??= new Map<string, string>());
    for (const entry of entries) {
      const replacing = held.get(entry.key);
      const label =
        entry.kind === "failed"
          ? entry.label
          : entry.failedCopy === undefined
            ? undefined
            : [NOT_DELIVERED_WORDS, ...entry.failedCopy.reasons].join(". ");
      if (label === undefined) {
        held.delete(entry.key);
      } else if (label !== replacing) {
        held.set(entry.key, label);
        if (!isFirstRead) {
          announce(label, "assertive", { replacing });
        }
      }
    }
  }, [entries, announce]);
  // The waiting rows whose delivery failed, as found on the queue's first read and since.
  const notDeliveredItemIds = useRef<Set<string> | undefined>(undefined);
  const { items, phase } = queue;
  useEffect(() => {
    if (phase === "reading") {
      return;
    }
    const isFirstRead = notDeliveredItemIds.current === undefined;
    const held = (notDeliveredItemIds.current ??= new Set<string>());
    for (const item of items) {
      if (!drawsWaitingRow(item) || item.state !== "notDelivered" || held.has(item.id)) {
        continue;
      }
      held.add(item.id);
      if (!isFirstRead) {
        const reasonLine = notDeliveredReasonLine(item.notDeliveredReason);
        announce(
          reasonLine === undefined ? NOT_DELIVERED_WORDS : `${NOT_DELIVERED_WORDS}. ${reasonLine}`,
          "assertive",
        );
      }
    }
  }, [items, phase, announce]);
}
