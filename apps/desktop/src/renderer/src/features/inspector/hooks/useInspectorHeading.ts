import { useLayoutEffect, useRef, type RefObject } from "react";
import {
  inspectorRequests,
  type InspectorDestination,
} from "#renderer/services/daemon/session/inspector.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Honor a section request even when it arrived before the pane mounted. */
export function useInspectorHeading<Element extends HTMLElement>(
  session: SessionStore,
  section: InspectorDestination,
  expand?: (open: boolean) => void,
): RefObject<Element | null> {
  const heading = useRef<Element>(null);
  const requests = inspectorRequests(session);
  useLayoutEffect(() => {
    const show = (target: InspectorDestination): void => {
      if (target !== section) return;
      requests.pending = undefined;
      expand?.(true);
      heading.current?.focus();
    };
    if (requests.pending !== undefined) show(requests.pending);
    return requests.opened.subscribe(show);
  }, [section, requests, expand]);
  return heading;
}
