// A child's steer box: a body typed for one child, sent as a message on that child's own queue.
//
// The box's text is a draft under the child's own key, and what it keeps beside it the session
// holds (`../forms.ts`), so a box turned to another child draws that child's text in the same
// render, a submit never sends text written for another one, and a new run of the same child keeps
// what is typed. Send takes the box's text, empties the box and sends, whether or not a turn is
// running, so the box is ready for the next steer at once; a child's steers leave in press order
// and none is refused here. What a sent steer says, waiting or not delivered, reads on its own row
// in the child's flow, so the box keeps no record of it. A steer the service refuses outright never
// reached the queue: its words come back after those of steers refused before it and ahead of
// anything typed since, and the line under the box reads `Send failed · <cause>`.

import { useCallback, useSyncExternalStore } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import type { DraftStore } from "#renderer/store/drafts.js";
import type { HeldValues } from "#renderer/store/session/held-values.js";
import { STEER_FORMS, SteerForms } from "../forms.js";
import { steerSendFailedRefusal } from "../refusals.js";
import { SendIconButton } from "../../components/SendIconButton.js";
import { COMPOSER_DRAFT_MAX_ROWS } from "../../bounds.js";
import { steerDraftKey } from "../../draft-line/draft-key.js";
import { useComposerDraftText } from "../../hooks/useComposerDraftText.js";
import type { RunControlDispatcher } from "../../run/controls/services/dispatch.js";

import "./SteerBox.css";

/**
 * What the steer box is given: the session and the child whose queue takes the message, the agent
 * it is named for, the provider running it, the run controls' dispatcher it sends through, and
 * where its draft and its sends are kept.
 */
export interface SteerBoxProps {
  readonly sessionId: string;
  /** The daemon's handle for the child the box steers. */
  readonly childHandle: string;
  /** The agent the box steers, as the transcript names it: `Steer <name>`. */
  readonly agentName: string;
  /** The provider running the child, which a refusal of a steer as too long names. */
  readonly providerName: string | undefined;
  readonly dispatcher: RunControlDispatcher;
  /** This window's unsent text, where the box's draft is kept under the child's own key. */
  readonly draftStore: DraftStore;
  /** What the session's store holds for its views, where each child's sends are kept. */
  readonly heldValues: HeldValues;
}

/** The box that sends a steer to one child. */
export function SteerBox(props: SteerBoxProps): React.JSX.Element {
  const { sessionId, childHandle, agentName, providerName, dispatcher, draftStore, heldValues } =
    props;
  const draftKey = steerDraftKey(sessionId, childHandle);
  const { text: body } = useComposerDraftText(draftStore, draftKey);
  const forms = heldValues.valueOf(STEER_FORMS, () => new SteerForms());
  const localRefusal = useSyncExternalStore(forms.subscribe, () => forms.refusalOf(childHandle));

  const onSubmit = useCallback(
    (event: React.FormEvent<HTMLFormElement>) => {
      event.preventDefault();
      // Read from the draft at the press, not this render, so a second press before the next
      // render finds the box already empty rather than sending the same words again.
      const content = draftStore.read(draftKey)?.text ?? "";
      // An empty steer sends nothing and says nothing: Send is already dimmed.
      if (content.trim().length === 0) {
        return;
      }
      draftStore.clear(draftKey);
      forms.press(childHandle);
      void forms
        .sendOrderOf(childHandle)
        .after(() => dispatcher.steer({ sessionId, childHandle, content }))
        .catch((rejection: unknown) => {
          const refusal = steerSendFailedRefusal(rejection, providerName);
          forms.returnRefused(childHandle, { store: draftStore, key: draftKey }, content, refusal);
        });
    },
    [draftStore, draftKey, forms, sessionId, childHandle, providerName, dispatcher],
  );

  return (
    <form className="meridian-run-composer" onSubmit={onSubmit}>
      <div className="meridian-run-composer__row">
        <TextBox
          className="meridian-run-composer__body meridian-form__input"
          fieldClassName="meridian-form__text-area"
          aria-label={`Steer ${agentName}`}
          placeholder={`Steer ${agentName}…`}
          value={body}
          rows={1}
          // The child's own composer, so it grows as the composer's line does.
          maxRows={COMPOSER_DRAFT_MAX_ROWS}
          onChange={(event) => {
            draftStore.write(draftKey, event.target.value);
          }}
        />
        <SendIconButton type="submit" size="compact" isEmpty={body.trim().length === 0} />
      </div>
      {localRefusal === undefined ? null : (
        <InlineRefusal
          code={localRefusal.code}
          detail={localRefusal.detail}
          attempt={localRefusal}
        />
      )}
    </form>
  );
}
