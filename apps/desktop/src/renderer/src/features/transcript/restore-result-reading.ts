import type { SessionRestoreCompletedPayload } from "@ai-sidekicks/contracts/session/restore";
import { skippedFileWords } from "#renderer/components/RestorePrompt/preview.js";
import { undoFailureWords } from "#renderer/lib/restore.js";
import { formatCount, quantity } from "#renderer/lib/wire/figures.js";
import type { SystemMessageContent } from "./system-messages/content.js";

/** The fold shows the cut. Every unresolved outcome stays on its durable completion row. */
export function readRestoreResult({
  result,
  snapshotName,
}: Pick<SessionRestoreCompletedPayload, "result" | "snapshotName">):
  | SystemMessageContent
  | undefined {
  if (result.outcome !== "restoreFinished") return undefined;

  const { failures, files, resend, restored } = result;
  if (restored === "nothing") {
    const label = undoFailureWords(failures);
    return {
      label: resend === "returned" ? `${label} · Edited message returned to draft` : label,
      failed: true,
    };
  }
  const parts: string[] = [];
  const skipped = files?.skipped ?? [];
  const incomplete = failures?.files !== undefined || skipped.length > 0;
  if (failures?.resend !== undefined) {
    parts.push("Resend failed", failures.resend.reason);
    if (restored === "conversationAndFiles" && files?.restoredFileCount && !incomplete) {
      parts.push("conversation and files restored");
    } else if (restored !== "files") {
      parts.push("conversation restored");
    }
  } else if (resend === "returned") {
    parts.push("Edited message returned to draft");
  }

  if (files !== undefined && incomplete) {
    if (files.restoredFileCount > 0) {
      parts.push(
        `Put back ${quantity(files.restoredFileCount, "file")}`,
        quantity(files.restoredLineCount, "line"),
      );
    }
    if (skipped.length > 0) parts.push(`${formatCount(skipped.length)} skipped`);
  } else if (restored === "files") {
    const point = snapshotName.replace(/^(Before|After)\b/u, (word) => word.toLowerCase());
    parts.push(
      files?.restoredFileCount === 0 ? "No files to restore" : `Files restored to ${point}`,
    );
  }
  if (failures?.files !== undefined) {
    parts.push(
      files?.restoredFileCount ? "Files not fully restored" : "Files not restored",
      failures.files.reason,
    );
  }
  if (failures?.conversation !== undefined) {
    parts.push("conversation not restored", failures.conversation.reason);
  }
  if (!parts.length) return undefined;
  return {
    label: parts.join(" · "),
    failed: Boolean(failures?.conversation || failures?.files || failures?.resend),
    summary: skipped.length > 0 ? skipped.map(skippedFileWords).join("\n") : undefined,
  };
}
