// The notifications list: what needs a person, then what finished, failed or changed. It offers no
// dismiss (an entry clears when the daemon sets `resolvedAt`, and opening one resolves nothing) and
// re-filters nothing. It performs no read: it is handed the reading, so it and the sessions list
// use one projection.

import { ListActionButton } from "#renderer/components/ListActionButton/ListActionButton.js";
import { useAgesNow } from "#renderer/hooks/useAgesNow.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { BellReading } from "#renderer/store/attention/bell.js";
import type { OpenNotification } from "./entry-place.js";
import { useNotificationCursor } from "./hooks/useNotificationCursor.js";
import { NotificationsListBody } from "./NotificationsListBody.js";

import "./NotificationsList.css";

/**
 * The notifications list: its heading over the `Waiting on you` and `Earlier` groups, every
 * entry's age advancing together on the list's one beat.
 */
export function NotificationsList(props: NotificationsListProps): React.JSX.Element {
  const { reading } = props;
  const clock = useClock();
  const cursor = useNotificationCursor(
    reading,
    props.onOpen !== undefined,
    props.firstEntryRef,
    props.onClose,
  );
  const nowMilliseconds = useAgesNow(
    clock,
    reading.phase === "read" ? reading.summary.liveItems.map((item) => item.createdAt) : [],
  );
  return (
    <section
      id={props.id}
      className="meridian-attention"
      aria-label="Notifications"
      onKeyDown={cursor.onKeyDown}
    >
      <header className="meridian-attention__head">
        <h2 className="meridian-attention__title">Notifications</h2>
        <ListActionButton
          label="Close notifications list"
          glyph="chevron-left"
          onClick={props.onClose}
        />
      </header>
      <div {...cursor.scrollProps} className="meridian-attention__scroll" tabIndex={-1}>
        <NotificationsListBody
          reading={reading}
          isForeground={props.isForeground}
          activeId={cursor.activeId}
          clock={clock}
          nowMilliseconds={nowMilliseconds}
          onOpen={props.onOpen}
        />
      </div>
    </section>
  );
}

interface NotificationsListProps {
  readonly id?: string;
  readonly isForeground: boolean;
  /** The frame can defer opening focus while a modal is still closing. */
  readonly firstEntryRef?: React.RefObject<HTMLElement | null>;
  readonly onClose: () => void;
  /** The destination and the session list share the same projection. */
  readonly reading: BellReading;
  readonly onOpen?: OpenNotification;
}
