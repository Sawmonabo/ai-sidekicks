import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { SessionShape } from "@ai-sidekicks/contracts/session/methods";

import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import {
  sessionDisplayTitleOf,
  type SessionDisplayTitle,
} from "#renderer/store/session/directory/display-title.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";

/** Draw the title the list knows, including renames, or the untitled words of a new draft. */
export function useSessionHeaderRead(
  sessionId: string | undefined,
  draftShape: SessionShape | undefined,
): {
  readonly title: SessionDisplayTitle | undefined;
  readonly entry: SessionListEntry | undefined;
} {
  const { directory } = useAttention();
  const entry = sessionId === undefined ? undefined : listedSessionOf(directory, sessionId);
  return { title: sessionDisplayTitleOf(entry ?? { shape: draftShape }), entry };
}
