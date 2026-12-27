import { useSyncExternalStore } from "react";
import type { RestorePromptProps } from "#renderer/components/RestorePrompt/RestorePrompt.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { sessionDirectoryFeedFor } from "../list-feed.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { sessionRestore, type SessionRestore } from "../restore.js";

/** Keep consent at its entry point. Only the session header owns an unconfirmed receipt. */
export function useRestorePrompt(
  session: SessionStore,
  location: string | undefined,
): {
  readonly restore: SessionRestore;
  readonly prompt: RestorePromptProps | undefined;
  readonly checkingReceipt: boolean;
} {
  const bridge = usePlatformBridge();
  const restore = sessionRestore(session, bridge, useBridgeClock());
  const current = useSyncExternalStore(restore.subscribe, () => {
    const active = restore.snapshot();
    if (location === undefined) return active?.checkReceipt === undefined ? undefined : active;
    return active?.location === location ? active : undefined;
  });
  const checkingReceipt = current?.checkReceipt !== undefined;
  const reading = checkingReceipt && location !== undefined ? undefined : current;
  const directory = useSessionDirectory(
    sessionDirectoryFeedFor(bridge),
    location !== undefined && (reading?.question?.preview.alsoChangedBy.length ?? 0) > 0,
  );
  if (reading === undefined) {
    return { restore, prompt: undefined, checkingReceipt };
  }
  const prompt: RestorePromptProps = {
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
  return { restore, prompt, checkingReceipt };
}
