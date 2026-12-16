// `/compact`: the session's compaction, asked through `session.context.compact` from the line or
// the palette alike, its answer read through `lib/compaction.ts`. Sent from the line it settles at
// the first of three: the session's reading turning `isCompacting` on, the answer `held`, or any
// other answer; the line clears then, and an answer that says the compaction did not compact is
// drawn beside the message box once it comes. An answer that says the provider has no compaction
// to ask, and `/compact` followed by words, which only the provider's own command takes, go to the
// provider as typed.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import {
  COMPACT_COMMAND_NAME,
  readCompactionNotApplied,
  type CompactionNotAppliedReading,
} from "#renderer/lib/compaction.js";
import { RefusalError, type Refusal } from "#renderer/lib/refusal/contract.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { commandFailedRefusal } from "#renderer/registries/commands/refusal.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { COMPOSE_COMMAND_GROUP } from "../contributions/commands.js";
import type { FollowedSessionContext } from "../followed-session-context.js";
import { SLASH_COMMAND_TRIGGER, splitFirstWord } from "../slash-command-syntax.js";
import type { CommandOutcome, ComposerCommandLine } from "../types.js";
import { CONSOLE_COMMAND_REFUSAL_ORIGIN } from "./console/recognizer.js";

/** What `/compact` needs to compact: the session it names and that session's context reading. */
export interface CompactionInput {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  /** Where the line learns that the compaction it asked for has started. */
  readonly sessionContext?: FollowedSessionContext;
}

/**
 * The palette entry and `/` row for compacting `sessionId`. Its act compacts as the line does and,
 * where the compaction did not compact, states the same line on the window's toast,
 * `Couldn't compact` with its cause where one is known; with no line to send, a provider with no
 * compaction to ask reads the same way.
 */
export function compactCommandDefinition(
  bridge: PlatformBridge,
  sessionId: SessionId,
): CommandDefinition {
  return {
    id: COMPACT_COMMAND_NAME,
    ...COMPACT_COMMAND_WORDS,
    group: COMPOSE_COMMAND_GROUP,
    when: WHEN_SESSION_ACTIVE,
    keywords: ["compact", "compaction", "context"],
    run: async () => {
      const refusal = lineRefusalFor(await compactSession(bridge, sessionId));
      if (refusal !== undefined) {
        throw new RefusalError(refusal);
      }
    },
  };
}

/**
 * Compact the session from a sent `/compact`. Settles once the compaction started, was held or
 * was answered; never rejects.
 */
export async function compactFromLine(
  line: ComposerCommandLine,
  input: CompactionInput,
): Promise<CommandOutcome> {
  if (splitFirstWord(line.text.slice(SLASH_COMMAND_TRIGGER.length)).rest.trim().length > 0) {
    return { status: "send-as-typed" };
  }
  // Begun before the call, so a reading that turns on while the call travels is heard.
  const startWait = input.sessionContext?.waitForCompactionStart();
  const answer = compactSession(input.bridge, input.sessionId);
  const first =
    startWait === undefined
      ? await answer
      : await Promise.race([
          answer,
          startWait.started.then((): CompactionStarted => COMPACTION_STARTED),
        ]);
  startWait?.stop();
  if (first.kind === "started") {
    return { status: "applied", lateRefusal: answer.then(lineRefusalFor) };
  }
  if (first.kind === "sendAsTyped") {
    return { status: "send-as-typed" };
  }
  return { status: "applied", lateRefusal: Promise.resolve(lineRefusalFor(first)) };
}

/** How a compaction was answered: taken, at once or held behind the running turn, or not. */
type CompactionAnswer = { readonly kind: "accepted" } | CompactionNotAppliedReading;

/** The race's arm for the session's reading turning `isCompacting` on. */
interface CompactionStarted {
  readonly kind: "started";
}

const COMPACTION_STARTED: CompactionStarted = { kind: "started" };

/** The row's description is its title, and its failure line reads its name: `Couldn't compact`. */
const COMPACT_COMMAND_WORDS = { title: "Summarize and free up context", name: "Compact" } as const;

/** Ask the session's compaction under a fresh key, and read the answer. Never rejects. */
async function compactSession(
  bridge: PlatformBridge,
  sessionId: SessionId,
): Promise<CompactionAnswer> {
  const reply = await callDaemon(bridge, "session.context.compact", {
    sessionId,
    clientIdempotencyKey: crypto.randomUUID(),
  });
  if (reply.status === "refused") {
    return readCompactionNotApplied(reply.refusal);
  }
  const { value } = reply;
  return value.status === "applied" || value.status === "held"
    ? { kind: "accepted" }
    : readCompactionNotApplied(value);
}

/**
 * The line an answer leaves, beside the message box once the line has cleared or on the window's
 * toast from the palette: none for a compaction taken, and `Couldn't compact`, with its cause
 * where one is known, for one that was not, a provider with no compaction to ask included, since
 * no sent word is left to go as typed.
 */
function lineRefusalFor(answer: CompactionAnswer): Refusal | undefined {
  return answer.kind === "accepted"
    ? undefined
    : commandFailedRefusal(CONSOLE_COMMAND_REFUSAL_ORIGIN, COMPACT_COMMAND_WORDS, answer.cause);
}
