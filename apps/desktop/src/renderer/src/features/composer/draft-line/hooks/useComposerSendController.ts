// Builds one composer's send controller from its props: the address the draft goes to, the
// commands its line runs, and the line's caret. The composer holds it, so Send
// and the command list send through the one controller, a picked row's line as Enter sends it.
// The address is read from the session store when an act runs, never subscribed to, so an event
// the store takes re-renders no part of the composer through this.

import { useCallback } from "react";

import type { Clock } from "#renderer/lib/clock.js";
import type { ComposerControls } from "#renderer/hooks/useComposerControls.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";

import { useCommandHandling } from "../../command-list/hooks/useCommandHandling.js";
import type { ConsoleCommandPredicate } from "../send/resolutions.js";
import type { ProviderCommandEnumeration } from "../../command-list/provider/enumeration.js";
import type { ComposerCommandLineHandlers } from "../../command-list/line-handlers.js";
import type { ComposerStaging } from "../../attachments/staging.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";
import { readComposerTarget } from "../../target.js";
import { draftLineIn, isCaretFreeFor } from "../caret.js";
import type { DraftLineCaret, SendController } from "../send/controller-contract.js";
import type { ComposerSendCalls } from "../send/dispatch.js";
import { useSendController } from "../send/hooks/useSendController.js";

/** What the composer's send controller is built from beyond the composer's own props. */
export type ComposerSendControllerInput = ComposerProps & {
  /** The daemon call a send makes. */
  readonly calls: ComposerSendCalls;
  /** The commands the line runs, such as `/workflow run <name>` and `/compact`. */
  readonly commandEnumeration: ProviderCommandEnumeration;
  readonly controls?: ComposerControls;
  readonly commandLineHandlers: ComposerCommandLineHandlers;
  /** What rides with the words, which the send carries. */
  readonly heldDraft: ComposerHeldDraft;
  readonly staging?: ComposerStaging | undefined;
  /** The composer region holding the line whose caret a failed send puts back. */
  readonly lineCaret: DraftLineCaret;
};

/** Send for the addressed draft, resolving to the wire call the addressed target admits. */
export function useComposerSendController(
  input: ComposerSendControllerInput,
): SendController & { readonly recognizeConsoleCommand: ConsoleCommandPredicate } {
  const { sessionStore } = input;
  const readTarget = useCallback(() => readComposerTarget(sessionStore), [sessionStore]);
  // Recognizer and executor are supplied together by the zone that owns both.
  const commandZone = useCommandHandling({
    readTarget,
    route: input.route,
    commandLineHandlers: input.commandLineHandlers,
    commandEnumeration: input.commandEnumeration,
    controls: input.controls,
  });
  const clock = useClock();
  const controller = useSendController({
    bridge: input.bridge,
    calls: input.calls,
    readTarget,
    draftStore: input.draftStore,
    heldDraft: input.heldDraft,
    staging: input.staging,
    waitForProject: input.waitForProject,
    sessionStore,
    clock,
    lineCaret: input.lineCaret,
    recognizeConsoleCommand: commandZone.recognizeConsoleCommand,
    commandExecutor: commandZone.commandExecutor,
  });
  return { ...controller, recognizeConsoleCommand: commandZone.recognizeConsoleCommand };
}

/**
 * The caret of the message line in `region`. It is put back on the frame after the words are
 * written back, once the line has drawn them, since a line drawing new words moves its caret, and
 * only while no other field takes typing unless a person explicitly asks to move focus.
 */
export function draftLineCaretIn(
  region: React.RefObject<HTMLElement | null>,
  clock: Clock,
  findLine: typeof draftLineIn = draftLineIn,
): DraftLineCaret {
  const lineOf = (): HTMLTextAreaElement | null =>
    region.current === null ? null : findLine(region.current);
  return {
    read: () => {
      const line = lineOf();
      return line === null
        ? undefined
        : {
            selectionStart: line.selectionStart,
            selectionEnd: line.selectionEnd,
            textLength: line.value.length,
          };
    },
    place: (selection, takeFocus = false) => {
      clock.scheduleFrame(() => {
        const line = lineOf();
        if (
          line === null ||
          region.current === null ||
          (!takeFocus && !isCaretFreeFor(region.current))
        ) {
          return;
        }
        const caret = typeof selection === "function" ? selection() : selection;
        if (!caret) return;
        line.focus();
        line.setSelectionRange(caret.selectionStart, caret.selectionEnd);
      });
    },
  };
}
