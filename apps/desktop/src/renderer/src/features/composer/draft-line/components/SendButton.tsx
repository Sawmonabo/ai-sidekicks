// The composer's one Send: the round control, Enter in the line, and the refusal under the line,
// drawn from the composer's send controller (`useComposerSendController.ts`). Send dims while the
// message carries no words, no staged file and no composed notes, but derives no eligibility, and
// the daemon refuses. A message that fails says so in the transcript, not under the line. A
// command's answer that came after its line cleared is held to one line, its whole words on the
// hover label, and the next key or edit in the line clears it.
//
// The disabled button covers only the pointer path: a second press in the same frame reaches
// the handler. A message's press takes the draft at once, so the second finds it empty; a console
// command keeps its line until it acts, so the controller's latch drops the second.

import { useEffect, useSyncExternalStore } from "react";

import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";

import { RefusalWithRemedy } from "../../components/RefusalWithRemedy/RefusalWithRemedy.js";
import { useRefusalBannerEscalation } from "../../hooks/useRefusalBannerEscalation.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";
import { carriesNothing } from "../send/router.js";
import { composerDraftKey } from "../draft-key.js";
import { useComposerDraftText } from "../../hooks/useComposerDraftText.js";
import { SendIconButton } from "../../components/SendIconButton.js";
import type { SendController } from "../send/controller-contract.js";
import { useSendControllerReading } from "../hooks/useSendControllerReading.js";
import { draftLineIn } from "../caret.js";

/** What Send is handed beyond the composer's own props. */
export type SendButtonProps = ComposerProps & {
  /** The composer's send controller, which the command list sends a picked row through too. */
  readonly controller: SendController;
  /** What rides with the words, which the dimmed circle reads. */
  readonly heldDraft: ComposerHeldDraft;
  /** The composer region whose line sends on Enter. */
  readonly region: React.RefObject<HTMLElement | null>;
};

/** The round Send control, Enter in the line and the refusal under it, for one controller. */
export function SendButton(props: SendButtonProps): React.JSX.Element {
  const { controller } = props;
  // Read here, where it is drawn, so an act's change re-renders Send alone.
  const { status, refusal, lateRefusal } = useSendControllerReading(controller.readings);
  // A send that learned the session is gone also escalates to a frame banner; the hook decides
  // which codes qualify and raises each condition once.
  useRefusalBannerEscalation(props.frameStore, refusal);
  const isSending = status === "sending";
  // Subscribed so the circle dims and lights as the line empties and fills.
  const draft = useComposerDraftText(
    props.draftStore,
    composerDraftKey(props.sessionStore.sessionId),
  );
  const held = useSyncExternalStore(props.heldDraft.subscribe, props.heldDraft.snapshot);
  useSendOnEnter(props.region, controller.send);
  useDismissLateRefusalOnEdit(props.region, controller.dismissLateRefusal);

  return (
    <>
      <SendIconButton
        type="button"
        size="regular"
        isEmpty={carriesNothing(draft.text, held.extras)}
        isSending={isSending}
        onPress={() => {
          void controller.send();
        }}
      />
      {lateRefusal === undefined ? null : (
        // Cut to the row, so its whole words are the hover label of the line they draw.
        <HoverLabel
          text={refusalCause(lateRefusal.code, lateRefusal.reason, lateRefusal.detail)}
          textRole="visible-text"
        >
          <div className="meridian-composer__send-refusal meridian-composer__send-refusal--late">
            <RefusalWithRemedy refusal={lateRefusal} />
          </div>
        </HoverLabel>
      )}
      {lateRefusal !== undefined || refusal === undefined ? null : (
        // Through the remedy join: a refusal such as `session.notFound` has a next move the
        // daemon's sentence lacks.
        <div className="meridian-composer__send-refusal">
          <RefusalWithRemedy refusal={refusal} />
        </div>
      )}
    </>
  );
}

/**
 * Send on Enter in the region's line; Shift+Enter, a key an input method composes and an Enter a
 * listener before this one already handled (the command list picking its row) do not.
 */
function useSendOnEnter(
  region: React.RefObject<HTMLElement | null>,
  send: () => Promise<void>,
): void {
  useEffect(() => {
    const element = region.current;
    if (element === null) {
      return undefined;
    }
    const onKeyDown = (event: KeyboardEvent): void => {
      if (
        event.key !== "Enter" ||
        event.defaultPrevented ||
        event.shiftKey ||
        event.isComposing ||
        event.target !== draftLineIn(element)
      ) {
        return;
      }
      event.preventDefault();
      void send();
    };
    element.addEventListener("keydown", onKeyDown);
    return () => {
      element.removeEventListener("keydown", onKeyDown);
    };
  }, [region, send]);
}

/**
 * Clear a command's late answer under the line at the person's next key or edit in the region's
 * line: read on capture, so a key the command list stops (Escape, the arrows) clears it too, and on
 * `input`, so a paste or a drop does. A line a send raises comes after the key that sent it.
 */
function useDismissLateRefusalOnEdit(
  region: React.RefObject<HTMLElement | null>,
  dismissLateRefusal: () => void,
): void {
  useEffect(() => {
    const element = region.current;
    if (element === null) {
      return undefined;
    }
    const onLineEvent = (event: Event): void => {
      if (event.target === draftLineIn(element)) {
        dismissLateRefusal();
      }
    };
    element.addEventListener("keydown", onLineEvent, { capture: true });
    element.addEventListener("input", onLineEvent);
    return () => {
      element.removeEventListener("keydown", onLineEvent, { capture: true });
      element.removeEventListener("input", onLineEvent);
    };
  }, [region, dismissLateRefusal]);
}
