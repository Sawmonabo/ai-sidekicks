// Whether the page list and the page sit side by side or take the screen one at a time.
//
// The break is the width the two panes' own content needs, measured rather than written down:
// side by side, the list's track fits its search field and page names and the page's track is no
// narrower than the page's own content, so a window too narrow for both pushes the page past the
// screen's edge, and that overflow is the signal. The width it needed is kept, and one at a time
// the screen tries side by side again when it is at least that wide, or when another page opens
// with a floor of its own; the measurement settles each try before anything paints. Resizes are
// heard, never polled: the screen's width and, side by side, the page pane's width. A change of
// the text size, which the window writes as the root's font size, moves every width the break is
// made of, so it tries again too.

import { useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { getWindow } from "@floating-ui/utils/dom";

import { watchElementsResize } from "#renderer/lib/element-resize.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { SettingsShownPane } from "./useFocusShownPane.js";

/** How the two panes share the screen. */
export type SettingsPaneArrangement = "side-by-side" | "one-at-a-time";

/** What the arrangement is measured from. */
export interface SettingsPaneArrangementOptions {
  /** The screen's own box, whose width the window sets. */
  readonly screen: HTMLElement | null;
  /** The page pane, the track that overflows when the two do not fit. */
  readonly pagePane: HTMLElement | null;
  readonly frameStore: WindowStore;
  readonly route: Extract<AppRoute, { kind: "settings" }>;
}

/** The arrangement the screen's width and its two panes' content allow. */
export function useSettingsPaneArrangement(options: SettingsPaneArrangementOptions): {
  readonly arrangement: SettingsPaneArrangement;
  readonly shownPane: SettingsShownPane;
  readonly pageRoute: SettingsPaneArrangementOptions["route"];
  /** False while a narrow list tries a wider layout for measurement alone. */
  readonly isPageOpen: boolean;
} {
  const { screen, pagePane, frameStore, route } = options;
  // The bare address steps back to the list. Keep this visit's page, including
  // the original selection, mounted behind it until a different page opens.
  const bareRoute = route.page === undefined ? route : undefined;
  const pageRoute = useWindowStore(frameStore, ({ routeShownBefore }) =>
    bareRoute && routeShownBefore?.kind === "settings" && routeShownBefore.page !== undefined
      ? routeShownBefore
      : route,
  );
  const [wideRoute, setWideRoute] = useState<typeof route>();
  const [arrangement, setArrangement] = useState<SettingsPaneArrangement>("side-by-side");
  // The width side by side last needed and did not get: a try narrower than it would fail.
  const neededWidthRef = useRef(0);

  // Opening a different page tries its own floor. Back keeps the narrow arrangement.
  useLayoutEffect(() => {
    setArrangement("side-by-side");
  }, [pageRoute.page]);

  const settleSideBySide = useEffectEvent(() => {
    if (screen === null || pagePane === null) return;
    const neededWidth = sideBySideShortfall(screen, pagePane);
    if (neededWidth !== undefined) {
      neededWidthRef.current = neededWidth;
      setArrangement("one-at-a-time");
    } else if (bareRoute && screen.clientWidth > 0) {
      // Only a real wide view opens a page on the bare address. A later
      // fold keeps it in front until the next Back or new address.
      setWideRoute(bareRoute);
    }
  });

  // Measure a new page or bare address before paint. A selection within the
  // same page only needs another check if it actually resizes the pane.
  useLayoutEffect(() => {
    if (arrangement === "side-by-side") settleSideBySide();
  }, [screen, pagePane, arrangement, pageRoute.page, bareRoute]);

  useLayoutEffect(() => {
    if (screen === null || pagePane === null) return;
    // A window drag usually changes both boxes in one frame. Settle once per delivery.
    const watch = watchElementsResize(getWindow(screen), (entries) => {
      if (arrangement === "side-by-side") {
        settleSideBySide();
      } else if (
        entries.some(
          ({ target, contentRect }) =>
            target === screen &&
            contentRect.width - foldedRailWidth(screen) >= neededWidthRef.current,
        )
      ) {
        setArrangement("side-by-side");
      }
    });
    watch.observe(screen);
    watch.observe(pagePane);
    // The root's inline style carries the text size; anything else written there costs one try.
    const textSizeObserver = new (getWindow(screen).MutationObserver)(() => {
      if (arrangement === "side-by-side") {
        settleSideBySide();
      } else {
        setArrangement("side-by-side");
      }
    });
    textSizeObserver.observe(screen.ownerDocument.documentElement, {
      attributes: true,
      attributeFilter: ["style"],
    });
    return () => {
      watch.disconnect();
      textSizeObserver.disconnect();
    };
  }, [screen, pagePane, arrangement]);

  const isPageOpen = bareRoute === undefined || wideRoute === bareRoute;
  const shownPane = arrangement === "side-by-side" ? "both" : isPageOpen ? "page" : "list";
  return { arrangement, shownPane, pageRoute, isPageOpen };
}

/** The space the frame lent the detail disappears again beside the list. */
function foldedRailWidth(screen: HTMLElement): number {
  const style = getWindow(screen).getComputedStyle(screen);
  return Number.parseFloat(style.getPropertyValue("--meridian-folded-rail")) || 0;
}

/**
 * The width side by side needs, when the page pane reaches past the screen's edge to the whole
 * pixel; `undefined` while the two fit.
 */
function sideBySideShortfall(screen: HTMLElement, pagePane: HTMLElement): number | undefined {
  const screenBox = screen.getBoundingClientRect();
  const pageRight = pagePane.getBoundingClientRect().right;
  return Math.round(pageRight) > Math.round(screenBox.right)
    ? Math.ceil(pageRight - screenBox.left)
    : undefined;
}
