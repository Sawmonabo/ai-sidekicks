import { refusalCause } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

/** Git supplies an actionable cause on refusal, including ambiguous repository selections. */
export function actionFailure(refusal: ExtendedRefusal, fallback?: string): string {
  return refusal.code === "git.action.unavailable"
    ? refusal.detail
    : (fallback ?? refusalCause(refusal.code, refusal.reason, refusal.detail));
}
