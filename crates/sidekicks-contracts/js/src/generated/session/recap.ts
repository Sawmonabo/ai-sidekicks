// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Automatic recaps of an unfocused session.

import type { WireInstant } from "../internal/wire-scalars.js";
import type { EventCursor, SessionId } from "./id.js";

/**
 * The selected conversation and the start of this uninterrupted absence.
 */
export interface SessionRecapRequest {
  /**
   * The session that remains selected.
   */
  sessionId: SessionId;
  /**
   * The latest event seen by the session subscription.
   */
  cursor: EventCursor;
  /**
   * When the window lost focus.
   */
  awaySince: WireInstant;
}
/**
 * A short account of the session's recent visible exchanges.
 */
export interface SessionRecapText {
  /**
   * Last completed lead turn, stable across unrelated usage updates and revisits.
   */
  turnCursor: EventCursor;
  /**
   * What the conversation was about and where it stopped.
   */
  summary: string;
  /**
   * An agreed next action or open question, if any.
   */
  nextAction: string | null;
}
/**
 * A recap, a later eligibility check, or neither when the session is ineligible.
 */
export interface SessionRecapResponse {
  /**
   * Text valid only while the same conversation remains current.
   */
  recap: SessionRecapText | null;
  /**
   * Milliseconds until another check if still away. Null ends scheduling.
   */
  checkAfterMs: number | null;
}
