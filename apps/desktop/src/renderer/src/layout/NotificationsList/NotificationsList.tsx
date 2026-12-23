// The notifications list: what needs a person, then what finished, failed or changed. It offers no
// dismiss (an entry clears when the daemon sets `resolvedAt`, and opening one resolves nothing) and
// re-filters nothing. It performs no read: it is handed the reading, so it and the sessions list
// use one projection.

import { useLayoutEffect, useRef } from "react";
import { ListActionButton } from "#renderer/components/ListActionButton/ListActionButton.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useAgesNow } from "#renderer/hooks/useAgesNow.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { type AttentionReading } from "#renderer/store/attention/summary.js";
import { useAttentionSettlementAnnouncement } from "./hooks/useAttentionSettlementAnnouncement.js";
import { NotificationsListBody } from "./NotificationsListBody.js";

import "./NotificationsList.css";

/** What the notifications list draws from: the attention reading and how to open an entry. */
export interface NotificationsListProps {
  readonly id?: string;
  /** Widening a window restores its list alongside the still-focused conversation. */
  readonly focusOnMount?: boolean;
  readonly onClose: () => void;
  /** The projection read's result; the destination performs it and the session list shares it. */
  readonly reading: AttentionReading;
  /**
   * Opens the place an entry lands on: its session, or its provider's section of Settings ›
   * Providers. Renderer-local navigation; resolves nothing.
   */
  readonly onOpen?: (place: AppRoute) => void;
}

/**
 * The notifications list: its heading over the `Waiting on you` and `Earlier` groups, every
 * entry's age advancing together on the list's one beat.
 */
export function NotificationsList(props: NotificationsListProps): React.JSX.Element {
  const { reading } = props;
  const clock = useClock();
  const list = useRef<HTMLDivElement>(null);
  const focusOnMount = useRef(props.focusOnMount !== false);
  const scroll = useDrawOverlayScrollbar(list);
  useAttentionSettlementAnnouncement(reading);
  useLayoutEffect(() => {
    if (!focusOnMount.current) return;
    const element = list.current;
    (element?.querySelector("button") ?? element)?.focus({ preventScroll: true });
  }, []);
  const nowMilliseconds = useAgesNow(
    clock,
    reading.phase === "read" ? reading.summary.liveItems.map((item) => item.createdAt) : [],
  );
  return (
    <section id={props.id} className="meridian-attention" aria-label="Notifications">
      <header className="meridian-attention__head">
        <h2 className="meridian-attention__title">Notifications</h2>
        <ListActionButton
          label="Close notifications list"
          glyph="chevron-left"
          onClick={props.onClose}
        />
      </header>
      <div ref={scroll} className="meridian-attention__scroll" tabIndex={-1}>
        <NotificationsListBody
          reading={reading}
          clock={clock}
          nowMilliseconds={nowMilliseconds}
          onOpen={props.onOpen}
        />
      </div>
    </section>
  );
}
