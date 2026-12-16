import { useSyncExternalStore } from "react";
import type { RestorePromptProps } from "#renderer/components/RestorePrompt/RestorePrompt.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { sessionDirectoryFeedFor } from "../list-feed.js";
import { sessionRestore } from "../restore.js";

/** Keep the question at its entry point through a redraw, changed stops and a refused attempt. */
export function useRestorePrompt(
  session: SessionStore,
  location: string,
): RestorePromptProps | undefined {
  const bridge = usePlatformBridge();
  const restore = sessionRestore(session, bridge);
  const reading = useSyncExternalStore(restore.subscribe, () => {
    const active = restore.snapshot();
    return active?.location === location ? active : undefined;
  });
  const directory = useSessionDirectory(
    sessionDirectoryFeedFor(bridge),
    (reading?.question?.preview.alsoChangedBy.length ?? 0) > 0,
  );
  if (reading === undefined) {
    return undefined;
  }
  return {
    reading,
    sessionName: (id) => {
      const entry = listedSessionOf(directory, id);
      return entry === undefined ? "another session" : sessionDisplayTitleOf(entry).text;
    },
    onInclude: (checked) => restore.includeAlsoChanged(checked),
    onCancel: () => restore.cancel(),
    onConfirm: () => {
      void restore.confirm(reading);
    },
  };
}
