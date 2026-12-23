import { createContext, useContext } from "react";

import type {
  findSessionLead,
  SessionAgentListFeed,
  SessionAgentListState,
} from "#renderer/store/agents/list.js";
import type { readLeadControls } from "#renderer/store/providers/lead.js";

interface ComposerLead {
  readonly lead: ReturnType<typeof findSessionLead>;
  readonly feed: SessionAgentListFeed;
  readonly agents: SessionAgentListState;
  readonly controls: ReturnType<typeof readLeadControls>;
}

/** One live reading for the composer and its pending actions. */
export const ComposerLeadContext: React.Context<ComposerLead | undefined> = createContext<
  ComposerLead | undefined
>(undefined);

/** Read the active session's controls and the provider binding they describe. */
export function useComposerLead(): ComposerLead {
  const lead = useContext(ComposerLeadContext);
  if (!lead) throw new Error("The composer needs the session's lead.");
  return lead;
}
