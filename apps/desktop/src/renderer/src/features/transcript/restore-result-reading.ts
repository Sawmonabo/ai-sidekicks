import type { SessionRestoreCompletedPayload } from "@ai-sidekicks/contracts/session/restore";

/** A cut is its own disclosure in the transcript. Only other results need a separate line. */
export function readRestoreResult({
  result,
  snapshotName,
}: Pick<SessionRestoreCompletedPayload, "result" | "snapshotName">): string | undefined {
  switch (result.outcome) {
    case "restartRequired":
    case "stopsChanged":
      return undefined;
    case "resendUnapplied":
      return `Resend failed · ${result.reason} · conversation and files restored`;
    case "restoreFinished": {
      const { failures } = result;
      switch (result.restored) {
        // A refusal stays where the person asked, and a cut draws its own disclosure.
        case "nothing":
        case "conversationAndFiles":
          return undefined;
        case "conversation":
          return failures?.files === undefined
            ? undefined
            : `Files not restored · ${failures.files.reason}`;
        case "files": {
          const restored = `Files restored to ${snapshotName.replace(/^(Before|After)\b/u, (word) => word.toLowerCase())}`;
          return failures?.conversation === undefined
            ? restored
            : `${restored} · conversation not restored · ${failures.conversation.reason}`;
        }
      }
    }
  }
}
