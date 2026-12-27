import type { ConversationStatus } from "@ai-sidekicks/contracts/session/directory";

/** Only the terminal's own report can say whether it is working or waiting. */
export function terminalStatus(status: ConversationStatus): string {
  if (status.writer === "unverified") return "Can’t verify who has this conversation open";
  switch (status.activity) {
    case "running":
      return "Working";
    case "waiting":
      return "Waiting for you";
    case "idle":
      return "Idle";
    case "done":
    case "failed":
    case undefined:
      return "Status unknown";
  }
}
