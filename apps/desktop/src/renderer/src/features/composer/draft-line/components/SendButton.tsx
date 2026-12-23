// The composer's one Send: the round control, Enter in the line, and the refusal under the line,
// drawn from the composer's send controller (`useComposerSendController.ts`). Send dims while the
// message carries no words, no staged file and no composed notes, but derives no eligibility, and
// the daemon refuses. A message that fails says so in the transcript, not under the line. A
// command refusal takes one line with its whole words on hover, until the next act.
//
// The disabled button covers only the pointer path: a second press in the same frame reaches
// the handler. A message's press takes the draft at once, so the second finds it empty; a console
// command keeps its line until it acts, so the controller's latch drops the second.

import { useEffect, useSyncExternalStore } from "react";

import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { refusalCause, refusedActCause } from "#renderer/lib/code-words.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";

import { RefusalWithRemedy } from "../../components/RefusalWithRemedy/RefusalWithRemedy.js";
import { useRefusalBannerEscalation } from "../../hooks/useRefusalBannerEscalation.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";
import { leadChangeFor } from "../../chips/lead-change.js";
import { carriesNothing } from "../send/router.js";
import { composerDraftKey } from "../draft-key.js";
import { useComposerDraftText } from "../../hooks/useComposerDraftText.js";
import { SendIconButton } from "../../components/SendIconButton.js";
import type { SendController } from "../send/controller-contract.js";
import { useSendControllerReading } from "../hooks/useSendControllerReading.js";
import { useSendKeybinding } from "../hooks/useSendKeybinding.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { onNextAct } from "#renderer/lib/next-act-events.js";
import { CONSOLE_COMMAND_REFUSAL_ORIGIN } from "../../command-list/console/recognizer.js";

/** What Send is handed beyond the composer's own props. */
export type SendButtonProps = ComposerProps & {
  /** The composer's send controller, which the command list sends a picked row through too. */
  readonly controller: SendController;
  readonly hasPendingFiles?: boolean;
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
  const change = leadChangeFor(props.sessionStore);
  const { isWriting } = useSyncExternalStore(change.subscribe, change.snapshot);
  // Subscribed so the circle dims and lights as the line empties and fills.
  const draft = useComposerDraftText(
    props.draftStore,
    composerDraftKey(props.sessionStore.sessionId),
  );
  const held = useSyncExternalStore(props.heldDraft.subscribe, props.heldDraft.snapshot);
  useSendKeybinding(props.region, controller.send);
  const commandRefusal: ExtendedRefusal | undefined =
    lateRefusal ??
    (refusal?.origin === CONSOLE_COMMAND_REFUSAL_ORIGIN || refusal?.code === "command-unexecutable"
      ? refusal
      : undefined);
  useDismissCommandRefusal(
    props.region,
    commandRefusal !== undefined,
    controller.dismissLateRefusal,
  );

  return (
    <>
      <SendIconButton
        type="button"
        size="regular"
        isEmpty={props.hasPendingFiles !== true && carriesNothing(draft.text, held.extras)}
        isSending={isSending}
        isDisabled={isWriting}
        onPress={() => {
          void controller.send();
        }}
      />
      {commandRefusal === undefined ? null : (
        // Cut to the row, so its whole words are the hover label of the line they draw.
        <HoverLabel
          text={
            refusedActCause(commandRefusal) ??
            refusalCause(commandRefusal.code, commandRefusal.reason, commandRefusal.detail)
          }
          textRole="visible-text"
        >
          <div className="meridian-composer__send-refusal meridian-composer__send-refusal--late">
            <RefusalWithRemedy refusal={commandRefusal} />
          </div>
        </HoverLabel>
      )}
      {commandRefusal !== undefined || refusal === undefined ? null : (
        // Through the remedy join: a refusal such as `session.notFound` has a next move the
        // daemon's sentence lacks.
        <div className="meridian-composer__send-refusal">
          <RefusalWithRemedy refusal={refusal} />
        </div>
      )}
    </>
  );
}

// Listen only while the answer stands. A paste can edit the line without a key press.
function useDismissCommandRefusal(
  region: React.RefObject<HTMLElement | null>,
  isVisible: boolean,
  dismiss: () => void,
): void {
  useEffect(() => {
    const element = region.current;
    if (!isVisible || element === null) return;
    const release = onNextAct(element.ownerDocument, dismiss);
    element.addEventListener("input", dismiss);
    return () => {
      release();
      element.removeEventListener("input", dismiss);
    };
  }, [region, isVisible, dismiss]);
}
