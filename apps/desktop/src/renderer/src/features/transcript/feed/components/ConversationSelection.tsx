import { SendToDraft } from "#renderer/components/SendToDraft/SendToDraft.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ViewportSelectionTracker } from "../../viewport/selection/tracker.js";
import { useConversationSelection } from "../hooks/useConversationSelection.js";

/** Position the action at the selected text while the viewport owns a selection. */
export function ConversationSelection(props: {
  readonly tracker: ViewportSelectionTracker;
  readonly read: () => Promise<string | undefined>;
  readonly sessionStore: SessionStore;
}): React.JSX.Element | null {
  const { tracker, sessionStore } = props;
  const end = useConversationSelection(tracker);
  return end === undefined ? null : (
    <SendToDraft
      end={end}
      read={props.read}
      append={(text) => sessionStore.composerRequests.appendToDraft(text)}
    />
  );
}
