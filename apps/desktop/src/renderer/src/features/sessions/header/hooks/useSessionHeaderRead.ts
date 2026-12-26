import { useContext } from "react";
import { SessionActionsContext } from "../../hooks/useSessionActions.js";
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
  readonly actions: React.ContextType<typeof SessionActionsContext>;
  readonly entry: SessionListEntry | undefined;
  readonly lastEntry: SessionListEntry | undefined;
} {
  const { directory } = useAttention();
  const actions = useContext(SessionActionsContext);
  const lastEntry =
    sessionId === undefined ? undefined : listedSessionOf(directory, sessionId, "lastListed");
  return {
    actions,
    title: sessionDisplayTitleOf(lastEntry ?? { shape: draftShape }),
    entry: actions?.isDirectoryCurrent() ? lastEntry : undefined,
    lastEntry,
  };
}
