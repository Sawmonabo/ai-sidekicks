// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Session tool calls as shown in the conversation.

import type { ToolCallId } from "../provider/tool-call.js";
import type { RunId } from "../run/id.js";

/**
 * The visible input and outcome of one session tool, matched to its provider call by id.
 */
export interface SessionToolUpdatedPayload {
  /**
   * The sending run.
   */
  runId: RunId;
  /**
   * The call in that run.
   */
  toolCallId: ToolCallId;
  /**
   * The word the person sees for the tool.
   */
  word: string;
  /**
   * The input beside the word.
   */
  subject: string;
  /**
   * The outcome or waiting status, once known.
   */
  result?: string;
  /**
   * The details that open below the result.
   */
  body?: string;
  /**
   * Whether the outcome is a failure.
   */
  failed: boolean;
}

export { validateSessionToolUpdatedPayload } from "../checks/session/tool.js";
