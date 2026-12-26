import { useLayoutEffect, useRef, type RefObject } from "react";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import type { InspectorFocus } from "#renderer/store/window/pane-open-requests.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Honor a section request even when it arrived before the pane mounted. */
export function useInspectorHeading<Element extends HTMLElement>(
  session: SessionStore,
  section: Exclude<InspectorFocus, "spend" | "tokens">,
  expand?: (open: boolean) => void,
): RefObject<Element | null> {
  const heading = useRef<Element>(null);
  const { paneOpenRequests: requests } = useSessionDestinations();
  const { sessionId } = session;
  useLayoutEffect(() => {
    const show = (): void => {
      if (!heading.current || !requests.takeInspectorFocus(sessionId, section)) return;
      expand?.(true);
      heading.current.focus();
    };
    return requests.onInspectorFocus(sessionId, section, show);
  }, [sessionId, section, requests, expand]);
  return heading;
}
