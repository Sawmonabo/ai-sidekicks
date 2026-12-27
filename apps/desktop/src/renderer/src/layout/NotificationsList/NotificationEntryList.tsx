import type { AttentionItem } from "@ai-sidekicks/contracts/attention";
import type { NotificationsListProps } from "./NotificationsList.js";
import type { BellSource } from "#renderer/store/attention/bell.js";
import { NotificationEntry } from "./NotificationEntry.js";

/** One group's entries as one list. */
export function NotificationEntryList(props: {
  readonly items: readonly AttentionItem[];
  readonly activeId: string | undefined;
  readonly nowMilliseconds: number;
  readonly onOpen: NotificationsListProps["onOpen"];
  readonly sources: ReadonlyMap<AttentionItem, BellSource> | undefined;
}): React.JSX.Element {
  return (
    <ul className="meridian-attention__items">
      {props.items.map((item) => {
        const source = props.sources?.get(item);
        const key = source ? JSON.stringify([source.machineId, item.id]) : item.id;
        const { onOpen } = props;
        return (
          <li key={key} data-notification-id={key}>
            <NotificationEntry
              item={item}
              machineName={source?.name}
              tabIndex={key === props.activeId ? 0 : -1}
              nowMilliseconds={props.nowMilliseconds}
              onOpen={source && onOpen ? (place) => onOpen(place, source.machineId) : onOpen}
            />
          </li>
        );
      })}
    </ul>
  );
}
