import { SharedFeed } from "#renderer/store/shared-feed.js";

/** One wakeup for the account feed and the authenticated carriers. A wake is a
 * chance to probe or retry. It does not prove the selected machine reachable. */
export function subscribeNetworkChange(listener: () => void): () => void {
  return changes.watch(listener);
}

const changes = new SharedFeed<void, number>(
  (notify) => {
    const events = new AbortController();
    const options = { signal: events.signal };
    window.addEventListener("online", () => notify(), options);
    window.addEventListener("offline", () => notify(), options);
    window.addEventListener(
      "pageshow",
      (event) => {
        if (event.persisted) notify();
      },
      options,
    );
    document.addEventListener(
      "visibilitychange",
      () => {
        if (!document.hidden) notify();
      },
      options,
    );
    if ("connection" in navigator && navigator.connection instanceof EventTarget)
      navigator.connection.addEventListener("change", () => notify(), options);
    return () => events.abort();
  },
  { initial: 0, open: () => (value) => value + 1 },
);
