import type { AppLinkTarget } from "@ai-sidekicks/contracts/app-link/target";
import type { AttentionItem } from "@ai-sidekicks/contracts/attention";

/** The bell and the app icon count the same outstanding requests for the person. */
export function isWaiting(item: AttentionItem): boolean {
  return (
    item.trigger !== "providerBuild" &&
    item.resolvedAt === undefined &&
    item.severity === "actionable"
  );
}

/** Where both the bell entry and the desktop banner lead, including an agent in a workflow. */
export function attentionTarget(
  item: Exclude<AttentionItem, { trigger: "providerBuild" }>,
): AppLinkTarget {
  const workflowRunId = item.trigger === "workflowNotify" ? item.runId : item.workflowRunId;
  return workflowRunId === undefined
    ? { kind: "session", sessionId: item.sessionId }
    : { kind: "workflowRun", workflowRunId };
}
