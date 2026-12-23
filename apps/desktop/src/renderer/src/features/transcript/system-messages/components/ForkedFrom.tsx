import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";

/** Keep the recorded name after a purge, and offer the link only while its destination exists. */
export function ForkedFrom({
  parent,
  label,
}: {
  readonly parent: string;
  readonly label: string;
}): React.JSX.Element {
  const directory = useSessionDirectory(sessionDirectoryFeedFor(usePlatformBridge()));
  const destinations = useSessionDestinations();
  if (listedSessionOf(directory, parent) === undefined) {
    return <span>{label}</span>;
  }
  return (
    <button
      type="button"
      className="meridian-clickable-word"
      data-copy-as-text=""
      onClick={() => destinations.openSession(parent)}
    >
      {label}
    </button>
  );
}
