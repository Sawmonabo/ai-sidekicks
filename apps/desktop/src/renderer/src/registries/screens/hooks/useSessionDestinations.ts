import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import { createContext, useContext, type Context } from "react";

import type { PaneOpenRequests } from "#renderer/store/window/pane-open-requests.js";
import type { ProjectDestination } from "#renderer/services/daemon/folder.js";

/** Where a folder choice can lead, in the window that asked for it. */
export interface SessionDestinations {
  readonly paneOpenRequests: PaneOpenRequests;
  readonly openProviderCommand: (owner: Window, request: ProviderPlaceRequest) => void;
  readonly openProviderSignIn: (owner: Window, accountId: ProviderAccountId) => void;
  readonly openSession: (sessionId: string) => void;
  readonly openClone: (project: ProjectDestination, focus: boolean) => void;
  readonly openDraft: (project: ProjectDestination | undefined, text?: string) => void;
}

/** The navigation shared by the picker and the conversation's folder remedies. */
export const SessionDestinationsContext: Context<SessionDestinations | undefined> = createContext<
  SessionDestinations | undefined
>(undefined);

/** Read the current view's destinations. A folder action always needs a view to open into. */
export function useSessionDestinations(): SessionDestinations {
  const destinations = useContext(SessionDestinationsContext);
  if (destinations === undefined) {
    throw new Error("No session destinations are registered for this view.");
  }
  return destinations;
}
