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

import type { ComposerProps } from "#renderer/registries/composer/registry.js";

import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { COMPOSER_REFUSAL_ORIGIN, sendFailedLabel } from "../send/refusals.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";
import { leadChangeFor } from "../../chips/lead-change.js";
import { carriesNothing } from "../send/router.js";
import { composerDraftKey } from "../draft-key.js";
import { useComposerDraft } from "../../hooks/useComposerDraft.js";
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
  readonly waitingForFiles?: boolean;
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
  const isSending = status === "sending";
  const change = leadChangeFor(props.sessionStore);
  const { isWriting } = useSyncExternalStore(change.subscribe, change.snapshot);
  // Subscribed so the circle dims and lights as the line empties and fills.
  const held = useSyncExternalStore(props.heldDraft.subscribe, props.heldDraft.snapshot);
  const empty = useComposerDraft(
    props.draftStore,
    composerDraftKey(props.sessionStore.sessionId),
    (entry) => props.hasPendingFiles !== true && carriesNothing(entry?.text ?? "", held.extras),
  );
  useSendKeybinding(props.region, controller.send);
  const failed: ExtendedRefusal | undefined = lateRefusal ?? refusal;
  const command =
    lateRefusal !== undefined ||
    failed?.origin === CONSOLE_COMMAND_REFUSAL_ORIGIN ||
    failed?.code === "command-unexecutable";
  useDismissCommandRefusal(props.region, command, controller.dismissLateRefusal);

  return (
    <>
      <SendIconButton
        type="button"
        size="regular"
        isEmpty={empty}
        isSending={isSending}
        isDisabled={isWriting || props.waitingForFiles === true}
        onPress={() => {
          void controller.send();
        }}
      />
      {failed && (
        <div
          className={
            command
              ? "meridian-composer__send-refusal meridian-composer__send-refusal--late"
              : "meridian-composer__send-refusal"
          }
        >
          <InlineRefusal
            code="composer-act-failed"
            detail={
              failed.origin === COMPOSER_REFUSAL_ORIGIN ||
              (failed.origin === CONSOLE_COMMAND_REFUSAL_ORIGIN && failed.code === "command-failed")
                ? failed.detail
                : sendFailedLabel(failed)
            }
            attempt={failed}
          />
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
