import type { ChangeRequestIdentity } from "@ai-sidekicks/contracts/git/hosting";
import type { SessionConvertedPayload } from "@ai-sidekicks/contracts/session/convert";
import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderPlaceRequest } from "@ai-sidekicks/contracts/provider/settings";
import type { LeadTurnRetry } from "@ai-sidekicks/contracts/run/queue";
import type { RunFailureCause } from "@ai-sidekicks/contracts/run/failure-cause";
import type {
  AgentRunStepLimitReachedPayload,
  SessionNoticePostedPayload,
  SessionSideQuestionAnsweredPayload,
} from "@ai-sidekicks/contracts/session/controls/events";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import type { WorktreeId } from "@ai-sidekicks/contracts/worktree/lifecycle";

import type { FilePathRef } from "#shared/preload-api.js";
import type { ReviewerBlock } from "#renderer/store/session/entities/vocabulary.js";

/** The row type the window assigns to a failed send, which has no event in the service log. */
export const SEND_FAILED_ROW_TYPE = "send-failed";

/** The words and actions of a single system message. */
export interface SystemMessageContent {
  /** A partial result can have the same event kind as a successful one. */
  readonly failed?: boolean;
  readonly lowerCredit?: Extract<
    SessionNoticePostedPayload,
    { kind: "lowerCreditModelOffered" }
  > & { readonly retryDismissal: boolean; readonly applying: boolean };
  readonly usage?: Extract<SessionNoticePostedPayload, { kind: "usageNoticeChanged" }>;
  readonly retry?: {
    readonly turn: LeadTurnRetry;
    readonly cause: Extract<
      RunFailureCause,
      {
        cause:
          | "retriesExhausted"
          | "planAllowanceExhausted"
          | "workspaceCreditsDepleted"
          | "flexCapacityUnavailable";
      }
    >;
  };
  readonly conversion?: SessionConvertedPayload;
  readonly sweptFrom?: WorktreeId;
  readonly label: string;
  readonly request?: ChangeRequestIdentity;
  readonly block?: ReviewerBlock;
  readonly command?: ProviderPlaceRequest;
  readonly signInAccount?: ProviderAccountId;
  readonly briefBy?: string;
  readonly parent?: string;
  readonly freshSessionId?: string;
  readonly limit?:
    | { readonly kind: "steps"; readonly event: AgentRunStepLimitReachedPayload }
    | { readonly kind: "spend" | "tokens"; readonly sessionId: string };
  readonly aside?: SessionSideQuestionAnsweredPayload & { readonly anchorCursor: EventCursor };
  readonly commit?: {
    readonly shortId: string;
    readonly commitId: string;
    readonly subject: string;
  };
  readonly detail?: string;
  readonly lastLines?: string;
  readonly summary?: string | undefined;
  readonly file?: { readonly ref: FilePathRef; readonly line: number | undefined };
}

/** Receipts fold the file list only when there are skipped paths to show. */
export function hasSummary(message: SystemMessageContent): boolean {
  return message.summary !== undefined || (message.conversion?.skippedCount ?? 0) > 0;
}

/** The brief and the loss list on one switch event fold independently. */
export function briefSummaryKey(rowId: string): string {
  return `brief:${rowId}`;
}
