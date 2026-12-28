import type {
  ConversationStatus,
  SessionActivity,
} from "@ai-sidekicks/contracts/session/directory";

/** The visible and spoken state of a session, child or workflow waiting on a person. */
export const WAITING_ON_YOU_WORDS = "Waiting on you";

/** Session pickers describe activity in lowercase alongside the mention. */
export function mentionActivityWords(activity: SessionActivity): string {
  return activity === "waiting" ? WAITING_ON_YOU_WORDS.toLowerCase() : activity;
}

/** Only the terminal's own report can say whether it is working or waiting. */
export function terminalStatus(status: ConversationStatus): string {
  switch (status.writer) {
    case "unverified":
      return "Can’t verify who has this conversation open";
    case "historyUnavailable":
      return "Can’t resume because the terminal history couldn’t be read. Your saved messages are still here.";
    case "reconciling":
      return "Checking terminal history…";
    case "diverged":
      return "Choose which conversation to continue";
    case "available":
    case "external":
      break;
  }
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
