// The person's compaction as the window names and reads it: the word `/compact`, and the one place
// a compaction that did not compact becomes words, from the answer's own `refused` and `failed`
// arms, a held compaction's end that carries the same arms, or a refusal from the service. The
// provider's own words are shown as it wrote them, one closing full stop dropped; a code reads
// through `code-words.ts` only where it is one the service registered, and where no plain words
// are known there is no cause.

import type { RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";
import type { CompactionNotApplied } from "@ai-sidekicks/contracts/provider/driver/compaction";

import { refusalWords } from "./code-words.js";
import type { ExtendedRefusal } from "./refusal/extensions.js";

/** The command's id and the word a person types for it, `/compact`, and how a held one reads. */
export const COMPACT_COMMAND_NAME = "compact";

/**
 * What a compaction that did not compact reads as: `sendAsTyped` where the provider has no
 * compaction of its own to ask, so the typed word goes to the provider instead, and `notCompacted`
 * for every other end. `cause` is the words drawn after ` · `, never cut to fit, or `undefined`
 * where none are known in plain words, so the line stops at its head.
 */
export type CompactionNotAppliedReading =
  | { readonly kind: "sendAsTyped"; readonly cause: string | undefined }
  | { readonly kind: "notCompacted"; readonly cause: string | undefined };

/**
 * Read how a compaction ended without compacting, from the answer's own end or from the
 * service's refusal of the call, as one cause in the window's words or none.
 */
export function readCompactionNotApplied(
  end: CompactionNotApplied | ExtendedRefusal,
): CompactionNotAppliedReading {
  if (!("status" in end)) {
    return {
      kind: end.code === PROVIDER_CAPABILITY_UNSUPPORTED_CODE ? "sendAsTyped" : "notCompacted",
      cause: refusalWords(end.code, end.reason),
    };
  }
  if (end.status === "refused") {
    return end.reason === "commandAbsent"
      ? { kind: "sendAsTyped", cause: undefined }
      : { kind: "notCompacted", cause: CONVERSATION_TOO_SHORT };
  }
  if (end.reason === "nothingToCompact") {
    return { kind: "notCompacted", cause: CONVERSATION_TOO_SHORT };
  }
  return {
    kind: "notCompacted",
    cause: end.detail === undefined ? undefined : withoutClosingFullStop(end.detail),
  };
}

/** The refusal of a provider that has no compaction to ask. */
const PROVIDER_CAPABILITY_UNSUPPORTED_CODE =
  "provider.capability.unsupported" satisfies RefusalCode;

/** The cause for a conversation with nothing in it to compact. */
const CONVERSATION_TOO_SHORT = "Conversation too short";

function withoutClosingFullStop(words: string): string {
  return words.endsWith(".") ? words.slice(0, -1) : words;
}
