import type {
  AgentRunRecoveryPreviewRequest,
  AgentRunRecoveryPreviewResponse,
} from "@ai-sidekicks/contracts/run/control";
import type {
  SessionRestoreFailures,
  SessionRestorePreviewResponse,
  SessionRestoreRequest,
  SessionRestoreScope,
  SessionRestoreTarget,
} from "@ai-sidekicks/contracts/session/restore";

/** Where a restore was requested. Each entry point shows its own question and error. */
export interface RestorePoint {
  readonly location: string;
  readonly sourceSequence?: number;
  readonly target: SessionRestoreTarget;
  readonly scope: SessionRestoreScope;
}

/** The preview the person saw, kept through a second question about changed stops. */
export interface RestoreQuestion {
  readonly preview: SessionRestorePreviewResponse;
  readonly request: SessionRestoreRequest;
  readonly interrupted: boolean;
  readonly hasDraft: boolean;
  /** Only a recovery undo answers a held question on confirmation. */
  readonly recovery?: AgentRunRecoveryPreviewRequest &
    Pick<AgentRunRecoveryPreviewResponse, "previewDigest">;
}

/** One session keeps one question even when its row scrolls out of the transcript window. */
export interface RestoreReading extends RestorePoint {
  readonly phase: "previewing" | "editing" | "asking" | "restoring" | "failed";
  readonly question?: RestoreQuestion;
  readonly failure?: string;
  /** Checks an unconfirmed press without submitting the restore a second time. */
  readonly checkReceipt?: () => void;
  readonly edit?: boolean;
}

/** When neither part ran, the same underlying failure can account for both. Show it once. */
export function undoFailureWords(failures: SessionRestoreFailures | undefined): string {
  const reasons = [
    failures?.conversation?.reason,
    failures?.files?.reason,
    failures?.resend?.reason,
  ].filter((reason) => reason !== undefined);
  return ["Undo failed", ...new Set(reasons)].join(" · ");
}
