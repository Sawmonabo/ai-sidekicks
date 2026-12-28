// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Session tool calls as shown in the conversation.

import type { ToolCallId } from "../provider/tool-call.js";
import type { RunId } from "../run/id.js";
import type { SessionMessageUpdatedPayload } from "./messaging.js";

/** The safe subject projected on a verified session opening without a hosted call update. */
export const SESSION_TOOL_SUBJECT_PAYLOAD_KEY = "sessionToolSubject" as const;

/**
 * A provider call always has a run and call id. A delivery instead requires
 * a message id, including for composer sends and detached terminal arrivals.
 */
export type SessionToolUpdate = SessionToolUpdatedPayload | SessionMessageUpdatedPayload;

/**
 * One original line and its exact visible text in a list or search.
 */
export interface SessionOutputItem {
  /**
   * One-based line in the original result.
   */
  line: number;
  /**
   * First UTF-8 byte in the visible body.
   */
  start: number;
  /**
   * Exclusive end in the visible body.
   */
  end: number;
}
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
   * Where list and search entries appear in the original result.
   */
  outputItems?: SessionOutputItem[];
  /**
   * UTF-8 byte offset of a settled wait's answer in the displayed result,
   * before any attachment count. The rest of the answer continues in the body.
   */
  waitAnswerStart?: number;
  /**
   * Start of a background question's answer in its successful task output, in UTF-16
   * code units. The provider-facing introduction stays in the stored tool result.
   */
  taskAnswerStart?: number;
  /**
   * Whether the outcome is a failure.
   */
  failed: boolean;
}

export {
  validateSessionOutputItem,
  validateSessionToolUpdate,
  validateSessionToolUpdatedPayload,
} from "../checks/session/tool.js";
