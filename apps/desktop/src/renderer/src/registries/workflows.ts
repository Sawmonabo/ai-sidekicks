import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowStepKey } from "@ai-sidekicks/contracts/workflow/run/step/record";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { SingleEntryRegistry } from "#renderer/lib/single-entry-registry.js";
import type { WorkflowMessage } from "#renderer/store/session/entities/vocabulary.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** Workflow activity shown in its own session or as one row in a conversation. */
export type WorkflowSessionProps =
  | {
      readonly question: (
        | { readonly kind: "chain"; readonly workflowRunId: WorkflowRunId }
        | { readonly kind: "form"; readonly step: WorkflowStepKey }
      ) & { readonly onAnswered: () => void };
    }
  | {
      readonly frameStore: WindowStore;
      readonly activity:
        | WorkflowMessage
        | { readonly kind: "history"; readonly sessionId: SessionId };
    };

/** The workflows feature owns its records wherever a session shows them. */
export const workflowSession: SingleEntryRegistry<React.ComponentType<WorkflowSessionProps>> =
  new SingleEntryRegistry("workflow activity", "one workflow view draws both progress and results");
