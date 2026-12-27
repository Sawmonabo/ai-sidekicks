// The composer's refusal vocabulary. A composer-side refusal is minted here from a closed code
// set; a daemon-side one is the daemon's own. Rejections are normalized once by `callDaemon`,
// so nothing here reads one. Send names only a known cause or the provider's own words.

import { providerEndWords } from "#shared/signal-words.js";
import { refusedActCause } from "#renderer/lib/code-words.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

/** Origin of every refusal the composer itself raises. */
export const COMPOSER_REFUSAL_ORIGIN = "composer";

/** Origin of a carried daemon rejection, so a daemon rule never reads as the console's decision. */
export const DAEMON_REFUSAL_ORIGIN = "daemon";

/**
 * Why the composer refused before reaching the wire. Closed: each code carries its own sentence.
 */
export const COMPOSER_REFUSAL_CODES = [
  "identifier-unparsable",
  "command-unexecutable",
  "ambiguous-session",
  "stale-session",
  "reading-sessions",
] as const;

/** One composer refusal code, derived from `COMPOSER_REFUSAL_CODES`. */
export type ComposerRefusalCode = (typeof COMPOSER_REFUSAL_CODES)[number];

/** Mint one composer-side refusal. */
export function composerRefusal(code: ComposerRefusalCode, detail: string): Refusal {
  return refuse(COMPOSER_REFUSAL_ORIGIN, code, detail);
}

/** The refusal for an identifier the registered wire schema would not accept. */
export function unparsableIdentifier(): Refusal {
  return composerRefusal("identifier-unparsable", "Send failed");
}

/** Show a known cause or the provider's own words beside a failed send. */
export function sendFailedLabel(refusal: ExtendedRefusal, provider?: string): string {
  if (refusal.code === "provider.process.ended" && provider !== undefined) {
    return `Send failed · ${providerEndWords(provider)}`;
  }
  const cause = refusedActCause(refusal);
  return cause === undefined ? "Send failed" : `Send failed · ${cause}`;
}
