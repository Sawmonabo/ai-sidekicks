import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";

/** A missing copy has no name or size. Keep its place and the reason it cannot be read. */
export function attachmentName(file: MessageAttachmentSummary): string {
  return file.fileName ?? (file.cause === "deleted" ? "File deleted" : "File unreadable");
}
