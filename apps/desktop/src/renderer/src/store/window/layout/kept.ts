// The kept window layout: which windows of session views were open and where each one was, keyed
// by window id, the id main's own place file keeps each window's place under. The app opens the
// window used last first and the rest from here. It holds every window open now, and the last one
// closed while none other is open, so a reopen brings that window back; it is read from storage,
// so each entry is checked.
//
// A window's place is its address, kept as the hash the route grammar writes, so the layout and
// the address bar speak one grammar. A link to one message is not kept: a restart lands on the
// session, not on the message a link once named. An address the persistence grammar cannot hold,
// one naming nothing to come back to, and one that no longer parses all keep the window and come
// back on the sessions list.

import { isIdentifierShaped } from "#renderer/lib/identifier-grammar.js";
import { formatRoute, parseRoute, DEFAULT_ROUTE, type AppRoute } from "#renderer/routing/routes.js";
import { skillRoute } from "#renderer/routing/readers.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import { type BlockPaneAddress } from "#renderer/routing/panes/address.js";
import { parsePaneAddress } from "#renderer/routing/panes/parse-address.js";
import {
  encodePaneEntity,
  readPaneEntityCandidate,
} from "#renderer/routing/panes/entity-record.js";
import { type SessionViews, type SessionView } from "./views.js";
import { isConsoleWindowId, paneWindowSubject } from "#shared/window/frame-name.js";
import type { PersistableValue } from "../../persistence/value-classes.js";
import type { PersistenceWriteResult, UiStateStore } from "../../persistence/ui-state-store.js";

/** One kept window: its id and the address it was on. */
export interface KeptWindow {
  readonly windowId: string;
  readonly route: AppRoute;
  readonly layout?: SessionViews;
  readonly pane?: BlockPaneAddress;
}

/** The global key the kept window layout is stored under. */
export const KEPT_WINDOWS_KEY = "windows";

/** The kept windows, in the order they were kept; empty when none were. */
export async function readKeptWindows(uiStateStore: UiStateStore): Promise<readonly KeptWindow[]> {
  const outcome = await uiStateStore.readGlobalOutcome(KEPT_WINDOWS_KEY);
  if (outcome.outcome === "failed") throw new Error("Could not read the saved windows.");
  if (outcome.outcome === "absent" || !isWireRecord(outcome.record.value)) return [];
  const windows: { kept: KeptWindow; order: number }[] = [];
  for (const [windowId, entry] of Object.entries(outcome.record.value)) {
    if (!isWireRecord(entry)) continue;
    const order = entry["order"];
    if (typeof order !== "number" || !Number.isSafeInteger(order)) continue;
    const route = keptRouteOf(entry["address"]);
    if (isConsoleWindowId(windowId)) {
      const views: SessionView[] = [];
      let focused = 0;
      for (let index = 0; ; index += 1) {
        const key = String(index);
        const address = entry[`view${key}`];
        if (address === undefined) break;
        const session = keptRouteOf(address);
        if (session.kind !== "session") continue;
        const width = entry[`width${key}`];
        if (entry["focus"] === index) focused = views.length;
        views.push({
          id: crypto.randomUUID(),
          wasRestored: true,
          route: session,
          width: typeof width === "number" && width > 0 && Number.isFinite(width) ? width : 1,
        });
      }
      if (views.length === 0 && route.kind === "session") {
        views.push({ id: crypto.randomUUID(), wasRestored: true, route, width: 1 });
      }
      windows.push({
        order,
        kept: { windowId, route, ...(views.length ? { layout: { views, focused } } : {}) },
      });
    } else {
      const subject = paneWindowSubject(windowId);
      if (!subject || route.kind !== "session" || route.sessionId !== subject.sessionId) continue;
      const pane = parsePaneAddress(subject.kind, readPaneEntityCandidate(entry));
      if (!("code" in pane) && pane.kind !== "transcript") {
        windows.push({ order, kept: { windowId, route, pane } });
      }
    }
  }
  return windows.sort((left, right) => left.order - right.order).map(({ kept }) => kept);
}

/**
 * Keep `windows` as the open windows, in this order. A refused write is counted on the store's
 * health, as every refused UI-state write is.
 */
export async function keepWindows(
  uiStateStore: UiStateStore,
  windows: readonly KeptWindow[],
): Promise<PersistenceWriteResult> {
  const layout: Record<string, PersistableValue> = {};
  windows.forEach(({ windowId, route, layout: row, pane }, order) => {
    const address = keptAddressOf(route);
    const entry: Record<string, PersistableValue> = {
      order,
      ...(address === undefined ? {} : { address }),
      ...(pane && "entity" in pane && pane.entity ? encodePaneEntity(pane.entity) : {}),
    };
    if (row && !pane) {
      let position = 0;
      row.views.forEach((view, index) => {
        const session = keptAddressOf(view.route);
        if (session === undefined) return;
        const key = String(position);
        entry[`view${key}`] = session;
        entry[`width${key}`] = view.width;
        if (index === row.focused) entry["focus"] = position;
        position += 1;
      });
    }
    layout[windowId] = entry;
  });
  return await uiStateStore.writeGlobal(KEPT_WINDOWS_KEY, "layout", layout);
}

/** The address a window is kept on, or `undefined` where it is kept with none. */
function keptAddressOf(route: AppRoute): string | undefined {
  switch (route.kind) {
    case "draft":
    case "not-found":
    case "pane-harness":
      return undefined;
    case "session":
      return identifierShapedOrNone(formatRoute({ kind: "session", sessionId: route.sessionId }));
    case "sidekicks":
      // A new definition's form comes back as the library: an unsaved form is not kept.
      return identifierShapedOrNone(
        formatRoute(route.definition === "new" ? { kind: "sidekicks" } : route),
      );
    case "skills":
      // A folder comes back at its entry file and the new-skill form as the list: a file path is
      // content, which the kept layout never holds, and an unsaved form is not kept.
      return identifierShapedOrNone(
        formatRoute(
          route.folder === "existing" ? skillRoute(route.skillId, undefined) : { kind: "skills" },
        ),
      );
    case "sessions":
    case "sidekicks-plugins":
    case "workflows":
    case "settings":
      return identifierShapedOrNone(formatRoute(route));
  }
}

function identifierShapedOrNone(address: string): string | undefined {
  return isIdentifierShaped(address) ? address : undefined;
}

/** The route a kept address reads as: the sessions list where it names nothing to come back to. */
function keptRouteOf(address: unknown): AppRoute {
  if (typeof address !== "string") {
    return DEFAULT_ROUTE;
  }
  const route = parseRoute(address);
  return route.kind === "not-found" || route.kind === "pane-harness" || route.kind === "draft"
    ? DEFAULT_ROUTE
    : route;
}
