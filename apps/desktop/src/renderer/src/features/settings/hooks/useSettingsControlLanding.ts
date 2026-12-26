import {
  createContext,
  useContext,
  useEffect,
  useLayoutEffect,
  useRef,
  type RefObject,
} from "react";

import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { settingsSelection } from "#renderer/routing/readers.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import type { SettingsControl } from "../types.js";
import { SettingsControlLanding } from "../control/landing.js";

/** A repeated hit creates a new route even at the same address. */
export const SettingsRouteContext: React.Context<AppRoute | undefined> = createContext<
  AppRoute | undefined
>(undefined);

/** Watch from arrival, before lazy bodies or resource reads can outlive a person's next act. */
export function useSettingsControlLanding(
  bodyRef: RefObject<HTMLElement | null>,
  headingRef: RefObject<HTMLElement | null> | undefined,
): void {
  const clock = useClock();
  const route = useContext(SettingsRouteContext);
  const pending = useRef<SettingsControlLanding | undefined>(undefined);
  useLayoutEffect(() => {
    const selection = route && settingsSelection(route);
    const pageBody = bodyRef.current;
    const heading = headingRef?.current;
    if (!pageBody || (!selection && !heading)) return;
    // Only the page's own declared anchors can match. Other selections still reach the page.
    const landing = new SettingsControlLanding(pageBody, selection, clock, heading);
    pending.current = landing;
    landing.watchInput();
    return () => {
      pending.current = undefined;
      landing.stop();
    };
  }, [bodyRef, headingRef, route, clock]);
  useEffect(() => {
    // A warmed page mounts with its panels already hidden. Base UI attaches their
    // beforematch listeners in child passive effects, after the layout pass.
    pending.current?.start();
  }, [bodyRef, headingRef, route, clock]);
}

/** If a field isn't offered until its prerequisite is set, land on that prerequisite. */
export function useSettingsPrerequisite(
  control: SettingsControl,
  unavailable: readonly SettingsControl[],
): SettingsControl {
  const route = useContext(SettingsRouteContext);
  const selection = route && settingsSelection(route);
  return unavailable.some((candidate) => candidate.id === selection) && selection !== undefined
    ? { ...control, id: selection }
    : control;
}
