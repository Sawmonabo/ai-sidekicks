import { PaneFrame } from "#renderer/components/PaneFrame/PaneFrame.js";
import { usePaneControls } from "#renderer/components/PaneFrame/usePaneControls.js";
import type { PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { InspectorPaneBody } from "./components/InspectorPaneBody.js";

/** Keep the heading and its Back action attached to the session on screen. */
export function InspectorPane(context: PaneContextOf<"inspector">): React.JSX.Element {
  const controls = usePaneControls();
  const sessionId = context.sessionStore?.sessionId;
  const directory = useSessionDirectory(sessionDirectoryFeedFor(context.bridge));
  const listing = sessionId ? listedSessionOf(directory, sessionId) : undefined;
  const heading = listing
    ? (listing.shape === "chat" ? "Workspace" : "Worktree") +
      " · " +
      sessionDisplayTitleOf(listing).text
    : "Inspector";
  return (
    <PaneFrame
      kind="inspector"
      sessionId={sessionId}
      entity={context.entity}
      heading={heading}
      onBack={controls?.onClose}
    >
      <InspectorPaneBody key={sessionId} context={context} />
    </PaneFrame>
  );
}
