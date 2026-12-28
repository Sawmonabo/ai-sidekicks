import { createContext, type Context } from "react";

import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";

/** Show a held start on Runs and keep its answer after the form closes. */
export type FollowHeldStart = (
  reply: Promise<DaemonReply<{ workflowRunId: WorkflowRunId }>>,
) => void;

/** Present while the background service holds new starts. */
export const HeldStartContext: Context<FollowHeldStart | undefined> = createContext<
  FollowHeldStart | undefined
>(undefined);
