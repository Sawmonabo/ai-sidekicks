import { createContext, useContext } from "react";
import type { AgentConfigUpdateRequest } from "@ai-sidekicks/contracts/agent/methods";
import type { CatalogAccount } from "#renderer/lib/provider-accounts/listing.js";

import type {
  findSessionLead,
  SessionAgentListFeed,
  SessionAgentListState,
} from "#renderer/store/agents/list.js";
import type { readLeadControls } from "#renderer/store/providers/lead.js";
import type { LeadChangeReading } from "../lead-change.js";

interface ComposerLead {
  readonly lead: ReturnType<typeof findSessionLead>;
  readonly account: CatalogAccount | undefined;
  readonly feed: SessionAgentListFeed;
  readonly agents: SessionAgentListState;
  readonly controls: ReturnType<typeof readLeadControls>;
  readonly change: LeadChangeReading;
  readonly configure: (
    act: string,
    request: Omit<AgentConfigUpdateRequest, "agentId">,
  ) => Promise<boolean>;
  readonly providerSwitch:
    | {
        readonly name: string;
        readonly interrupt: (() => void) | undefined;
        readonly isWriting: boolean;
      }
    | undefined;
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
