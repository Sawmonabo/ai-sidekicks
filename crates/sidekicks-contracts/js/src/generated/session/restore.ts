// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Undo: the dry run, the undo itself with edit and resend, the event every undo settles with, and the list of a session's snapshots.

import type { AgentTreeMember } from "../agent/tree.js";
import type {
  AttachmentReferenceList,
  MessageAttachmentSummary,
} from "../artifacts/attachment-reference.js";
import type { CommandOutputId, CommandPartyId } from "../command.js";
import type { WireInstant } from "../internal/wire-scalars.js";
import type { ToolCallId } from "../provider/tool-call.js";
import type { Sha256Hex } from "../release-manifest.js";
import type { AgentRunRecoveryPreviewRequest, RunRecoveryUndo } from "../run/control.js";
import type { RunId } from "../run/id.js";
import type { QueueItemId, QueuedSkillPick, SessionMention } from "../run/queue.js";
import type { EventCursor, SessionId } from "./id.js";

/** The explanation beside each file left in place by a fork or restore. */
export const SESSION_RESTORE_SKIP_LABELS = {
  alsoChanged: "also changed by another session",
  branchMovedByCommand: "a Git command moved the branch",
  changedSinceCapture: "changed since capture or couldn’t be verified",
  directoryMoved: "folder moved",
  hardLink: "hard link",
  noPlaceOnVolume: "no storage location outside the checkout on this volume",
  notARegularFile: "not a regular file",
  symbolicLink: "symbolic link",
  tooLarge: "too large to keep",
  unmerged: "unresolved merge conflict",
} as const;

/**
 * The daemon-minted id of one of a session's snapshots. Opaque to every client.
 */
export type SnapshotId = string & { readonly __brand: "SnapshotId" };
/**
 * The point an undo goes back to: before one of the person's messages, or a snapshot.
 */
export type SessionRestoreTarget =
  | {
      kind: "message";
      /**
       * The message's cursor in the session's history.
       */
      anchorCursor: EventCursor;
    }
  | {
      kind: "afterTurn";
      /**
       * The opening message's cursor in the session's history.
       */
      anchorCursor: EventCursor;
    }
  | {
      kind: "bringBack";
      /**
       * The checkpoint taken before applying the changes.
       */
      snapshotId: SnapshotId;
    }
  | {
      kind: "snapshot";
      /**
       * The snapshot.
       */
      snapshotId: SnapshotId;
    };
/**
 * What an undo is asked to put back.
 */
export type SessionRestoreScope = "conversationAndFiles" | "conversation" | "files";
/**
 * One part an undo puts back on its own.
 */
export type SessionRestorePart = "conversation" | "files";
/**
 * What a finished undo put back: a scope, or nothing.
 */
export type SessionRestoredScope = "conversationAndFiles" | "conversation" | "files" | "nothing";
/**
 * Why a file is skipped rather than put back.
 */
export type SessionRestoreSkipReason =
  | "symbolicLink"
  | "hardLink"
  | "notARegularFile"
  | "directoryMoved"
  | "tooLarge"
  | "noPlaceOnVolume"
  | "branchMovedByCommand"
  | "alsoChanged"
  | "changedSinceCapture"
  | "unmerged";
/**
 * An action whose changes the checkpoint store could not establish.
 */
export type SessionRestoreUncoveredWork =
  | {
      kind: "command";
      /**
       * The command as run.
       */
      command: string;
      /**
       * The tool call where a provider named it.
       */
      toolCallId?: ToolCallId;
    }
  | {
      kind: "edit";
      /**
       * The affected path.
       */
      path: string;
      /**
       * The file change item or tool call, when the provider supplied an ID.
       */
      toolCallId?: ToolCallId;
    }
  | {
      kind: "turn";
      /**
       * The run whose turn this was.
       */
      runId: RunId;
      /**
       * Its turn number on the run.
       */
      turnNumber: number;
      /**
       * The prompt that opened this turn.
       */
      openingWords: string;
      /**
       * The former working folder when the turn stayed behind on a move.
       */
      leftIn?: string;
      /**
       * Whether the capture could not be checked, so its absence is uncertain.
       */
      unchecked: boolean;
    }
  | {
      kind: "unrecordedCommand";
    };
/**
 * Once the service takes an edit, only the service can send it or return it to the draft.
 */
export type SessionRestoreResendState = "returned" | "sent";
/**
 * The combined result of a restore and any resend, or a request for further consent.
 */
export type SessionRestoreOutcome =
  | {
      outcome: "restoreFinished";
      /**
       * The pressed message and its group in send order, empty when the conversation stayed.
       */
      draft: SessionRestoreResend[];
      /**
       * The files of the draft messages, in message and staging order.
       */
      draftFiles: MessageAttachmentSummary[];
      /**
       * What was asked.
       */
      requested: SessionRestoreScope;
      /**
       * What went back.
       */
      restored: SessionRestoredScope;
      /**
       * What the files part did, including verified replacements and skipped paths.
       */
      files?: SessionRestoreFileOutcome;
      /**
       * The daemon's reason for each asked-for part that did not go back.
       */
      failures?: SessionRestoreFailures;
      /**
       * Where the submitted edit went. Absent if the service never took it.
       */
      resend?: SessionRestoreResendState;
    }
  | {
      outcome: "restartRequired";
      /**
       * Whether the refusal left an earlier cut unconfirmed.
       */
      interrupted: boolean;
      /**
       * The full set of running work, including work started before the undo point.
       */
      stops: SessionRestoreStops;
    }
  | {
      outcome: "stopsChanged";
      /**
       * What the undo would stop now.
       */
      stops: SessionRestoreStops;
    };
/**
 * Identify the original undo without answering a question or submitting work again.
 */
export type SessionRestoreReceiptRequest =
  | {
      kind: "restore";
      /**
       * The exact request, including its original idempotency key.
       */
      request: SessionRestoreRequest;
    }
  | {
      kind: "recovery";
      /**
       * The original run and question, even after the question closes.
       */
      question: AgentRunRecoveryPreviewRequest;
      /**
       * The consent that accompanied this answer.
       */
      undo: RunRecoveryUndo;
    };
/**
 * A read of the original request after losing its reply. Only the service resumes work.
 */
export type SessionRestoreReceiptResponse =
  | {
      kind: "absent";
    }
  | {
      kind: "pending";
    }
  | {
      kind: "finished";
      /**
       * The saved outcome, including any unresolved failures.
       */
      result: SessionRestoreOutcome;
    };

/**
 * Asks for a session's snapshots. A chat session has none.
 */
export interface SessionSnapshotListRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
}
/**
 * One snapshot: its id, the name the inspector shows (`Before <turn>`), and when it was taken.
 */
export interface SessionSnapshotSummary {
  /**
   * The snapshot.
   */
  snapshotId: SnapshotId;
  /**
   * The name the inspector shows.
   */
  name: string;
  /**
   * When it was taken.
   */
  createdAt: WireInstant;
}
/**
 * A session's snapshots.
 */
export interface SessionSnapshotListResponse {
  /**
   * The snapshots.
   */
  snapshots: SessionSnapshotSummary[];
}
/**
 * A file an undo leaves as it is, and why. A skip is always named and never stops the undo.
 */
export interface SessionRestoreSkippedFile {
  /**
   * The file.
   */
  path: string;
  /**
   * Why it is skipped.
   */
  reason: SessionRestoreSkipReason;
}
/**
 * Paths another session working in the same folder also changed since the point.
 */
export interface SessionRestoreAlsoChanged {
  /**
   * The other session.
   */
  sessionId: SessionId;
  /**
   * The paths it changed.
   */
  paths: string[];
}
/**
 * What an undo stops, each started after its point and still running, with the lead's own live
 * turn where a restore of the files alone ends it: the dry run names them, and the undo is sent
 * back the ones the person agreed to stop.
 */
export interface SessionRestoreStops {
  /**
   * One live output ID per command the person agreed to stop.
   */
  commandOutputIds: CommandOutputId[];
  /**
   * The commands whose wrapper started after the point and whose command the provider has not
   * named yet, each by its wrapper's admission.
   */
  unnamedCommandWrappers: CommandPartyId[];
  /**
   * The running agents.
   */
  agents: AgentTreeMember[];
  /**
   * The lead run whose live turn a restore of the files alone ends, counted with the agents.
   */
  leadRunId?: RunId;
}
/**
 * Asks what an undo would do, and changes nothing.
 */
export interface SessionRestorePreviewRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The point to go back to.
   */
  target: SessionRestoreTarget;
  /**
   * What to put back.
   */
  scope: SessionRestoreScope;
}
/**
 * What an undo would do. `fileCount` and `lineCount` are the files it would put back and the
 * lines across them; `stops` names the agents and commands started after the point that are still
 * running, which the undo stops first. `ignoredFolders` and `commandsRanAfterPoint` feed the
 * notice shown whenever a command ran after the point; `alsoChangedBy` names the paths another
 * session changed since the point.
 */
export interface SessionRestorePreviewResponse {
  /**
   * The files it would put back.
   */
  fileCount: number;
  /**
   * The lines across them.
   */
  lineCount: number;
  /**
   * The files it would skip.
   */
  skipped: SessionRestoreSkippedFile[];
  /**
   * The agents and commands started after the point that are still running, and the lead's
   * live turn where a restore of the files alone ends it.
   */
  stops: SessionRestoreStops;
  /**
   * Whether stopped agents will be unable to resume once the conversation is cut.
   */
  cannotResume: boolean;
  /**
   * The folders the project ignores, never put back.
   */
  ignoredFolders: string[];
  /**
   * Whether a command ran after the point.
   */
  commandsRanAfterPoint: boolean;
  /**
   * The paths other sessions changed since the point.
   */
  alsoChangedBy: SessionRestoreAlsoChanged[];
  /**
   * The previewed versions of shared files and provider-only changes, echoed on restore.
   */
  comparedFiles: Sha256Hex[];
  /**
   * The person's messages that undo together with the target because they reached the
   * provider together, from the group's first, in send order, which the ask counts; empty
   * where the undo goes back to the target alone.
   */
  undoneTogether: QueueItemId[];
  /**
   * The number of messages the cut takes, including those past the pressed group.
   */
  undoneMessageCount: number;
  /**
   * The original pressed message, for an edit before resending.
   */
  pressedMessage?: SessionRestoreResend;
  /**
   * The pressed message's files in staging order.
   */
  pressedFiles: MessageAttachmentSummary[];
  /**
   * Words at the opening when a cut reaches past the pressed message.
   */
  openingWords?: string;
  /**
   * Edits, commands and turn ends with no confirmed capture.
   */
  uncoveredWork: SessionRestoreUncoveredWork[];
}
/**
 * The edited message an edit and resend sends once the undo has applied, with its files, the
 * skills picked for it and the output-speed level its turn alone runs at, as a send carries them;
 * like a send, it holds words or at least one file.
 */
export interface SessionRestoreResend {
  /**
   * The exact session names and identities chosen with these words.
   */
  mentions?: SessionMention[];
  /**
   * Relative paths picked in the text, for display only.
   */
  fileMentions?: string[];
  /**
   * The edited message's words; blank only where `attachments` holds a file.
   */
  content: string;
  /**
   * Its files, where it has any.
   */
  attachments?: AttachmentReferenceList;
  /**
   * Each skill picked for it, in the order picked.
   */
  skills?: QueuedSkillPick[];
  /**
   * The output-speed level its turn alone runs at.
   */
  outputSpeedForTurn?: string;
}
/**
 * Undoes to a point, and with `resend` sends an edited message from there in the same call.
 * `clientIdempotencyKey` is unique within the session, so a retried undo never cuts twice.
 * `includeAlsoChanged` names just the other sessions and paths approved in the preview.
 * `resend` goes only with the conversation and the files together; a narrower scope is refused.
 * `stops` names what the person agreed the undo stops; when more runs now, nothing moves and the
 * undo answers what it would stop.
 */
export interface SessionRestoreRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The point to go back to.
   */
  target: SessionRestoreTarget;
  /**
   * What to put back.
   */
  scope: SessionRestoreScope;
  /**
   * The client's key for this undo.
   */
  clientIdempotencyKey: string;
  /**
   * Other sessions' changes to include. A new path or session still stays untouched.
   */
  includeAlsoChanged: SessionRestoreAlsoChanged[];
  /**
   * Only the versions shown at preview may replace shared or provider-only work.
   */
  comparedFiles: Sha256Hex[];
  /**
   * The commands and agents the person agreed the undo stops, as the dry run named them.
   */
  stops: SessionRestoreStops;
  /**
   * The person agreed to restart with these stops after the driver offered it.
   */
  restartAgreed?: boolean;
  /**
   * The edited message to send once the undo has applied.
   */
  resend?: SessionRestoreResend;
}
/**
 * Why one part did not go back, an undo's asked-for part or the conversation a turn too long
 * for the context window was to be cut out of: the provider's own words where it gave them,
 * else the daemon's.
 */
export interface SessionRestoreFailure {
  /**
   * The refusal code, for choosing the line the caller shows.
   */
  code: string;
  /**
   * The reason.
   */
  reason: string;
}
/**
 * The daemon's unresolved reasons, including a partial file restore and a failed resend.
 */
export interface SessionRestoreFailures {
  /**
   * Why the conversation did not go back.
   */
  conversation?: SessionRestoreFailure;
  /**
   * Why some or all files did not go back, even when a file outcome is present.
   */
  files?: SessionRestoreFailure;
  /**
   * Why the edited message could not be sent after a cut.
   */
  resend?: SessionRestoreFailure;
}
/**
 * What the files part of an undo actually did: the files it put back, the lines across them, and
 * every file it skipped with the reason. These are the undo's own figures, not the dry run's,
 * because the folder can change between the two.
 */
export interface SessionRestoreFileOutcome {
  /**
   * The files put back.
   */
  restoredFileCount: number;
  /**
   * The lines across them.
   */
  restoredLineCount: number;
  /**
   * The files skipped.
   */
  skipped: SessionRestoreSkippedFile[];
}
/**
 * The payload of `session.restore.completed`: one stored record per undo, carrying its result. The
 * conversation cut is also recorded by the run's own rolled-back event.
 */
export interface SessionRestoreCompletedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The point the undo went back to.
   */
  target: SessionRestoreTarget;
  /**
   * The name the inspector shows at this point, including its opening words.
   */
  snapshotName: string;
  /**
   * What it reported.
   */
  result: SessionRestoreOutcome;
}

export {
  validateSessionRestoreCompletedPayload,
  validateSessionRestoreFailure,
  validateSessionRestoreFailures,
  validateSessionRestoreFileOutcome,
  validateSessionRestoreOutcome,
  validateSessionRestoreResend,
  validateSessionRestoreResendState,
  validateSessionRestoreScope,
  validateSessionRestoreSkipReason,
  validateSessionRestoreSkippedFile,
  validateSessionRestoreStops,
  validateSessionRestoreTarget,
  validateSessionRestoredScope,
  validateSnapshotId,
} from "../checks/session/restore.js";

/** The methods of {@link SESSION_RESTORE_METHOD_DESCRIPTORS}, each with its kind. */
export interface SessionRestoreMethodDescriptors {
  readonly "session.restore.preview": {
    readonly method: "session.restore.preview";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.restore": {
    readonly method: "session.restore";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "session.restore.receipt": {
    readonly method: "session.restore.receipt";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.snapshot.list": {
    readonly method: "session.snapshot.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link SESSION_RESTORE_METHOD_DESCRIPTORS}. */
export interface SessionRestoreMethodTypes {
  readonly "session.restore.preview": {
    readonly params: SessionRestorePreviewRequest;
    readonly result: SessionRestorePreviewResponse;
  };
  readonly "session.restore": {
    readonly params: SessionRestoreRequest;
    readonly result: SessionRestoreOutcome;
  };
  readonly "session.restore.receipt": {
    readonly params: SessionRestoreReceiptRequest;
    readonly result: SessionRestoreReceiptResponse;
  };
  readonly "session.snapshot.list": {
    readonly params: SessionSnapshotListRequest;
    readonly result: SessionSnapshotListResponse;
  };
}
/** The undo methods, each with its types. */
export const SESSION_RESTORE_METHOD_DESCRIPTORS: SessionRestoreMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.restore.preview": /* @__PURE__ */ Object.freeze({
      method: "session.restore.preview",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.restore": /* @__PURE__ */ Object.freeze({
      method: "session.restore",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "session.restore.receipt": /* @__PURE__ */ Object.freeze({
      method: "session.restore.receipt",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.snapshot.list": /* @__PURE__ */ Object.freeze({
      method: "session.snapshot.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
