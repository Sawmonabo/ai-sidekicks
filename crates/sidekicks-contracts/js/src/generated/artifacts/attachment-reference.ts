// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The attachments a message carries: artifact ids in the order they were staged, and each one as a reader draws it, the staged file's summary or the marker in the place of a file whose stored copy no longer reads.

import type { SessionAttachmentSummary } from "../session/draft.js";
import type { ArtifactId } from "./id.js";

/**
 * A message's attachments: artifact ids, kept in the order the sender staged them. How many a
 * message carries is what the daemon and the provider accept, never a count of the app's own.
 */
export type AttachmentReferenceList = ArtifactId[];
/**
 * Why an attachment could not be bound to its stored copy.
 */
export type UnresolvedAttachmentCause = "deleted" | "unreadable";
/**
 * One of a message's files as a reader draws it: the staged file's summary, or the marker in its
 * place where its stored copy no longer reads.
 */
export type MessageAttachmentSummary = SessionAttachmentSummary | UnresolvedAttachmentMarker;

/**
 * The marker in the place of an attachment the daemon could not bind to its stored copy, so a
 * list keeps its length and order and its reader reads why the file is missing. It carries none
 * of a stored file's members, so a reader tells the two apart by `fileName`.
 */
export interface UnresolvedAttachmentMarker {
  /**
   * The attachment's artifact.
   */
  artifactId: ArtifactId;
  /**
   * Why it could not be bound.
   */
  cause: UnresolvedAttachmentCause;
  /**
   * Never present: a missing file has no stored name.
   */
  fileName?: never;
  /**
   * Never present: a missing file has no media type read from its bytes.
   */
  mimeType?: never;
  /**
   * Never present: a missing file has no measured size.
   */
  sizeBytes?: never;
}

export {
  validateAttachmentReferenceList,
  validateMessageAttachmentSummary,
  validateUnresolvedAttachmentCause,
  validateUnresolvedAttachmentMarker,
} from "../checks/artifacts/attachment-reference.js";
