// The two-way binding between the window's location hash and the frame's route. The hash
// drives the route when a window is opened by URL, the address is edited or Back is pressed; the
// route drives the hash when the rail or palette navigates, as a new history entry or, for a move
// that only follows a cursor or one the address already entered, in place of the current one; a
// move off a session that no longer exists steps back to the entry before it where a new entry led
// in, and otherwise takes the gone session's entry in place.
//
// Two rules make the loop terminate. A write is not news: writing the hash raises `hashchange`,
// and adopting that echo can revert a route the person chose in the same commit and flip the
// window between two destinations, so the binding ignores exactly the one hash it wrote, once.
// And the hash projects the route the store holds now, not the one a render closed over: an
// adopt earlier in the same commit has already moved the store on.
//
// An address change a screen holding unsaved edits has not let go of (its question is open, or
// it answered no) puts the address back on the route still shown as a new entry, so a refused
// Back keeps the entry it would have returned to. A yes then steps back over that entry to the
// address the change named, so the window's history holds no copy of it and the next Back moves.

import { useContext, useEffect, useRef } from "react";

import type { MachineNavigation } from "#renderer/services/platform/bridge.js";
import { routesAreEqual } from "#renderer/routing/readers.js";
import { formatRoute, parseRoute } from "#renderer/routing/routes.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { type WindowStore } from "#renderer/store/window/store.js";
import { BrowserBackContext } from "#renderer/hooks/useBrowserBack.js";
import { bindBrowserBack, replaceBrowserAddress } from "../browser-back.js";

/**
 * Bind `ownerWindow`'s location hash to its route, in both directions.
 *
 * @param hash The caller's live hash subscription, passed in so the window holds one
 *   `hashchange` subscription: the same value seeds the store and drives this binding.
 */
export function useHashRouteBinding(
  frameStore: WindowStore,
  hash: string,
  ownerWindow: Window,
  web = false,
  machines?: MachineNavigation,
): void {
  // The hash this binding wrote and has not yet heard back; a ref, since nothing renders from it.
  const unheardWrite = useRef<string | undefined>(undefined);
  // The hash a refused address change pushed back, once a yes means the next route write steps
  // back over it.
  const restoredEntry = useRef<string | undefined>(undefined);

  const route = useWindowStore(frameStore, (state) => state.route);
  const back = useContext(BrowserBackContext);
  // A delayed lookup must not take a later navigation away from the user.
  useEffect(() => () => machines?.cancelAddress(), [route, machines]);
  useEffect(
    () => (web && back ? bindBrowserBack(ownerWindow, frameStore, back) : undefined),
    [web, ownerWindow, frameStore, back],
  );

  useEffect(() => {
    const echo = unheardWrite.current;
    unheardWrite.current = undefined;
    // Set only once this change is put back, so a move that commits at once steps over nothing.
    const putBack: { hash?: string } = {};
    const stepBackOverRestored = (): void => {
      restoredEntry.current = putBack.hash;
    };
    if (hash === echo) return;
    const shown = frameStore.getState().route;
    if (machines) {
      const target = parseRoute(hash);
      if (!routesAreEqual(shown, target)) {
        if (target.kind === "session") {
          // Leave the current address in place while the owner answers.
          // A positive answer still goes through the ordinary leave guard.
          if (shown.kind !== "not-found") {
            const current = formatRoute(shown);
            if (web) replaceBrowserAddress(ownerWindow, current);
            else
              ownerWindow.history.replaceState(
                null,
                "",
                new URL(current, ownerWindow.location.href).href,
              );
          }
          machines.openAddress(target, () => frameStore.adoptHash(hash));
          return;
        }
        machines.cancelAddress();
      }
    }
    if (frameStore.adoptHash(hash, stepBackOverRestored)) {
      return;
    }
    // The route did not move, so the route → hash effect below will not run for it.
    if (shown.kind === "not-found") {
      return;
    }
    putBack.hash = formatRoute(shown);
    unheardWrite.current = putBack.hash;
    if (web) replaceBrowserAddress(ownerWindow, putBack.hash);
    else ownerWindow.location.hash = putBack.hash;
  }, [frameStore, hash, ownerWindow, web, machines]);

  // Route → hash. A `not-found` route is left unpublished: formatting it back would destroy
  // the text the person typed before they could fix it.
  useEffect(() => {
    const { route: current, routeHistoryWrite } = frameStore.getState();
    // Taken before any return, so it applies to this write alone.
    const restored = restoredEntry.current;
    restoredEntry.current = undefined;
    if (current.kind === "not-found") {
      return;
    }
    const desired = formatRoute(current);
    if (ownerWindow.location.hash === desired) {
      return;
    }
    unheardWrite.current = desired;
    if (web) {
      replaceBrowserAddress(ownerWindow, desired);
    } else if (
      (restored !== undefined && ownerWindow.location.hash === restored) ||
      routeHistoryWrite === "back"
    ) {
      // The entry before the restored one is the address the yes followed; the entry before a
      // session that no longer exists is the screen the move off it returns to.
      ownerWindow.history.back();
    } else if (routeHistoryWrite === "replace") {
      // Resolved against the window's own address: a window's blank document resolves a bare
      // fragment against its opener's address, so it would load the opener's page in its place.
      ownerWindow.location.replace(new URL(desired, ownerWindow.location.href).href);
    } else {
      ownerWindow.location.hash = desired;
    }
  }, [frameStore, route, ownerWindow, web]);
}
