import type { AttentionItem } from "@ai-sidekicks/contracts/attention";
import type { AppRoute } from "#renderer/routing/routes.js";
import { NotificationEntry } from "./NotificationEntry.js";

/** One group's entries as one list. */
export function NotificationEntryList(props: {
  readonly items: readonly AttentionItem[];
  readonly activeId: string | undefined;
  readonly nowMilliseconds: number;
  readonly onOpen: ((place: AppRoute) => void) | undefined;
}): React.JSX.Element {
  return (
    <ul className="meridian-attention__items">
      {props.items.map((item) => (
        <li key={item.id} data-notification-id={item.id}>
          <NotificationEntry
            item={item}
            tabIndex={item.id === props.activeId ? 0 : -1}
            nowMilliseconds={props.nowMilliseconds}
            onOpen={props.onOpen}
          />
        </li>
      ))}
    </ul>
  );
}
