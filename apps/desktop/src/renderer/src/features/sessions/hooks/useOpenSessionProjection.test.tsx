// What the open-session projection promises, driven against the real registry. It follows
// every open session, and it lets a closed one go, because a listener left on a store the
// registry dropped leaks with every session a window opens and closes. Each is asserted with
// its opposite in the same case. Only the read is stood in for: releasing acts on a real
// subscription.

import { render } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { SessionStoreRegistry } from "#renderer/store/session/registry.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import {
  readsNothing,
  openingPageLimit,
  offScreenRowLimit,
} from "#test/helpers/session/store/fixtures.js";
import { countStoreListeners } from "#test/helpers/session/store/listeners.js";
import { OpenSessionRowProjection, useOpenSessionProjection } from "./useOpenSessionProjection.js";
import type { SessionListRow } from "../rows/list-row.js";

/**
 * Establish a base state on an open store, the way a completed read would. A store holding one
 * takes another only as a repair, so a later one lands after a failed read.
 */
function establish(
  store: SessionStore,
  options: { readonly cursor: number; readonly touchedAtIso: string },
): void {
  if (store.snapshot().initialized) {
    store.markReadFailed();
  }
  store.initialize({
    shape: "project",
    cursor: options.cursor,
    entities: [
      {
        kind: "session",
        id: store.sessionId,
        state: "active",
        touchedAt: options.touchedAtIso,
      },
    ],
  });
}

/** A registry holding the named sessions, each with a base state. */
function registryHolding(sessionIds: readonly string[]): SessionStoreRegistry {
  const registry = new SessionStoreRegistry({
    openingPageLimit,
    offScreenRowLimit,
    read: readsNothing,
  });
  for (const sessionId of sessionIds) {
    establish(registry.open(sessionId), { cursor: 0, touchedAtIso: "2026-01-01T10:00:00.000Z" });
  }
  return registry;
}

describe("OpenSessionRowProjection", () => {
  it("holds no subscription once the last subscriber has gone", () => {
    const registry = registryHolding(["session-a"]);
    const store = registry.peek("session-a");
    if (store === undefined) {
      throw new Error("the registry did not open the session");
    }
    const liveListeners = countStoreListeners(store);
    const projection = new OpenSessionRowProjection(registry);
    let notifications = 0;
    const release = projection.subscribe(() => {
      notifications += 1;
    });
    // Negative control, taken first: while subscribed, it is woken.
    establish(store, { cursor: 1, touchedAtIso: "2026-01-01T12:00:00.000Z" });
    const wokenWhileSubscribed = notifications;
    expect(wokenWhileSubscribed).toBeGreaterThan(0);
    expect(liveListeners()).toBe(1);

    release();

    expect(projection.subscribedSessionIds).toStrictEqual([]);
    // Counted on the store: with no subscriber left, a listener left behind notifies nobody.
    expect(liveListeners()).toBe(0);
    establish(store, { cursor: 2, touchedAtIso: "2026-01-01T13:00:00.000Z" });
    expect(notifications).toBe(wokenWhileSubscribed);
  });
});

describe("useOpenSessionProjection", () => {
  function OpenSessionRowsProbe(props: {
    readonly registry: SessionStoreRegistry;
    readonly seen: SessionListRow[][];
  }): React.JSX.Element {
    const { rows } = useOpenSessionProjection(props.registry);
    props.seen.push([...rows]);
    return <p>{rows.map((row) => row.sessionId).join(",")}</p>;
  }

  it("follows a replaced registry rather than the one it dropped", () => {
    const seen: SessionListRow[][] = [];
    const mounted = render(
      <OpenSessionRowsProbe registry={registryHolding(["session-a"])} seen={seen} />,
    );

    mounted.rerender(
      <OpenSessionRowsProbe registry={registryHolding(["session-b"])} seen={seen} />,
    );

    expect(mounted.container.textContent).toBe("session-b");
  });
});

describe("the degradation fold beside the rows", () => {
  it("re-reads when a store degrades under a live projection", () => {
    const registry = registryHolding(["session-a"]);
    const projection = new OpenSessionRowProjection(registry);
    let notifications = 0;
    projection.subscribe(() => {
      notifications += 1;
    });

    registry.peek("session-a")?.markDegraded("sequence-gap");

    expect(notifications).toBeGreaterThan(0);
    expect(projection.readDegradedCause()).toBe("sequence-gap");
  });
});
