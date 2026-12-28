import { useRelatedSessions } from "#renderer/registries/screens/hooks/useRelatedSessions.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";

/** Keep the recorded name after a purge, and offer the link only while its destination exists. */
export function ForkedFrom({
  sessionId,
  parent,
  label,
}: {
  readonly sessionId: string | undefined;
  readonly parent: string;
  readonly label: string;
}): React.JSX.Element {
  const directory = useSessionDirectory(sessionDirectoryFeedFor(usePlatformBridge()));
  const local = listedSessionOf(directory, parent, "lastListed");
  const { related, open } = useRelatedSessions(
    !local && sessionId ? readSessionId(sessionId) : undefined,
    directory,
  );
  if (!local && !related?.some((link) => link.sessionId === parent)) {
    return <span>{label}</span>;
  }
  return (
    <button
      type="button"
      className="meridian-clickable-word"
      data-copy-as-text=""
      onClick={() => open(parent)}
    >
      {label}
    </button>
  );
}
