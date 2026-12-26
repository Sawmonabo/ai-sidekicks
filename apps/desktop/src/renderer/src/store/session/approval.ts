import { createContext } from "react";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { SessionStore } from "./store.js";

/** The writable session owning the approval surfaces, including its child transcripts. */
export const ApprovalSession = createContext<SessionStore | undefined>(undefined);

/** A child can reveal the current request in the composer that owns its answer. */
export const ApprovalLocation = createContext<
  { readonly runId: RunId; readonly reveal: () => void } | undefined
>(undefined);
