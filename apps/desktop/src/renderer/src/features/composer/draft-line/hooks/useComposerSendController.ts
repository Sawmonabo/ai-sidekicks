// Builds one composer's send controller from its props: the address the draft goes to, the
// commands its line runs, the line's caret and the frame's banner. The composer holds it, so Send
// and the command list send through the one controller, a picked row's line as Enter sends it.
// The address and the lead's provider name are read from the session store when an act runs, never
// subscribed to, so an event the store takes re-renders no part of the composer through this.

import { useCallback, useMemo } from "react";

import type { Clock } from "#renderer/lib/clock.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { selectPartition, selectStandingEvents } from "#renderer/store/session/selectors.js";

import { useCommandHandling } from "../../command-list/hooks/useCommandHandling.js";
import type { ComposerCommandLineHandlers } from "../../command-list/line-handlers.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";
import { isBannerClass } from "../../refusal-banner-selection.js";
import { readLeadProviderName, resolveComposerTarget } from "../../target.js";
import { draftLineIn, isCaretFreeFor } from "../caret.js";
import type { DraftLineCaret, SendController } from "../send/controller-contract.js";
import type { ComposerSendCalls } from "../send/dispatch.js";
import { useSendController } from "../send/hooks/useSendController.js";

/** What the composer's send controller is built from beyond the composer's own props. */
export type ComposerSendControllerInput = ComposerProps & {
  /** The daemon call a send makes. */
  readonly calls: ComposerSendCalls;
  /** The commands the line runs, such as `/workflow run <name>` and `/compact`. */
  readonly commandLineHandlers: ComposerCommandLineHandlers;
  /** What rides with the words, which the send carries. */
  readonly heldDraft: ComposerHeldDraft;
  /** The composer region holding the line whose caret a failed send puts back. */
  readonly region: React.RefObject<HTMLElement | null>;
};

/** Send for the addressed draft, resolving to the wire call the addressed target admits. */
export function useComposerSendController(input: ComposerSendControllerInput): SendController {
  const { sessionStore } = input;
  const readTarget = useCallback(() => {
    const state = sessionStore.snapshot();
    return resolveComposerTarget({
      sessionId: sessionStore.sessionId,
      standingEvents: selectStandingEvents(state),
      runs: selectPartition(state, "run"),
    });
  }, [sessionStore]);
  // The provider list is a context that changes only with the providers, so it is read here.
  const sections = useProviderSections();
  const readProviderName = useCallback(
    () => readLeadProviderName(selectStandingEvents(sessionStore.snapshot()), sections),
    [sessionStore, sections],
  );
  // Recognizer and executor are supplied together by the zone that owns both.
  const commandZone = useCommandHandling({
    route: input.route,
    commandLineHandlers: input.commandLineHandlers,
  });
  const clock = useClock();
  const { region, frameStore } = input;
  const lineCaret = useMemo(() => draftLineCaretIn(region, clock), [region, clock]);
  // A failed send whose refusal changes what the whole session can do raises the frame's banner.
  const raiseRefusalBanner = useCallback(
    (refusal: Refusal) => {
      if (isBannerClass(refusal)) {
        frameStore.raiseRefusalBanner(refusal);
      }
    },
    [frameStore],
  );
  return useSendController({
    bridge: input.bridge,
    calls: input.calls,
    readTarget,
    draftStore: input.draftStore,
    heldDraft: input.heldDraft,
    sessionStore,
    clock,
    readProviderName,
    lineCaret,
    raiseRefusalBanner,
    recognizeConsoleCommand: commandZone.recognizeConsoleCommand,
    commandExecutor: commandZone.commandExecutor,
  });
}

/**
 * The caret of the message line in `region`. It is put back on the frame after the words are
 * written back, once the line has drawn them, since a line drawing new words moves its caret, and
 * only while no field outside the region takes typing.
 */
function draftLineCaretIn(
  region: React.RefObject<HTMLElement | null>,
  clock: Clock,
): DraftLineCaret {
  const lineOf = (): HTMLTextAreaElement | null =>
    region.current === null ? null : draftLineIn(region.current);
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
    place: (caret) => {
      clock.scheduleFrame(() => {
        const line = lineOf();
        if (line === null || region.current === null || !isCaretFreeFor(region.current)) {
          return;
        }
        line.focus();
        line.setSelectionRange(caret.selectionStart, caret.selectionEnd);
      });
    },
  };
}
