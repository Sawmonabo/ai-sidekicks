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
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { mountedTranscript } from "#renderer/registries/transcript/registry.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { DraftStore } from "#renderer/store/drafts.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { Clock } from "#renderer/lib/clock.js";
import { blockedGoalCommand, goalCommand } from "../../command-list/goal.js";
import {
  blockedCommand,
  commandScope,
  resolveCommand,
} from "../../command-list/console/recognizer.js";
import { instantOf } from "../../draft-line/send/delivery.js";
import { leaveMessageEdit } from "../../draft-line/returned-words.js";
import { STEER_FORMS, SteerForms } from "../forms.js";
import { steerSendFailedRefusal } from "../refusals.js";
import { SendIconButton } from "../../components/SendIconButton.js";
import { COMPOSER_DRAFT_MAX_ROWS } from "../../bounds.js";
import { steerDraftKey } from "../../draft-line/draft-key.js";
import { useComposerDraftText } from "../../hooks/useComposerDraftText.js";
import type { RunControlDispatcher } from "../../run/controls/services/dispatch.js";

import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";
import { isPlainEscape } from "#renderer/lib/editable-target.js";
import "./SteerBox.css";

/** The child the box steers, the dispatcher and where the box keeps its draft and pending sends. */
export interface SteerBoxProps {
  readonly sessionStore: SessionStore;
  readonly clock: Clock;
  /** The daemon's handle for the child the box steers. */
  readonly childHandle: string;
  readonly onSteerQueued?: (() => void) | undefined;
  /** A provider's own helper shares its parent's process and has no agent of its own. */
  readonly agent?: { readonly id: string; readonly bridge: PlatformBridge } | undefined;
  readonly provider?: ProviderSection | undefined;
  /** The agent the box steers, as the transcript names it: `Steer <name>`. */
  readonly agentName: string | null;
  readonly dispatcher: RunControlDispatcher;
  /** This window's unsent text, where the box's draft is kept under the child's own key. */
  readonly draftStore: DraftStore;
  readonly editor?: DraftStore | undefined;
}

/** The box that sends a steer to one child. */
export function SteerBox(props: SteerBoxProps): React.JSX.Element {
  const { sessionStore, childHandle, agentName, agent, dispatcher, draftStore, clock, provider } =
    props;
  const { onSteerQueued } = props;
  const { sessionId, heldValues, sentMessages, composerRequests } = sessionStore;
  const matchesSend = useLocalKeybinding("composer.send");
  const label = agentName === null ? "Steer" : `Steer ${agentName}`;
  const editing = useSyncExternalStore(composerRequests.subscribe, composerRequests.editSnapshot);
  const draftKey = steerDraftKey(sessionId, childHandle);
  const activeDraft = props.editor ?? draftStore;
  const { text: body } = useComposerDraftText(activeDraft, draftKey);
  const forms = heldValues.valueOf(STEER_FORMS, () => new SteerForms());
  const localRefusal = useSyncExternalStore(forms.subscribe, () => forms.refusalOf(childHandle));

  const onSubmit = useCallback(
    (event: React.FormEvent<HTMLFormElement>) => {
      event.preventDefault();
      // Read from the draft at the press, not this render, so a second press before the next
      // render finds the box already empty rather than sending the same words again.
      const content = activeDraft.read(draftKey)?.text ?? "";
      // An empty steer sends nothing and says nothing: Send is already dimmed.
      if (content.trim().length === 0) {
        return;
      }
      const clientIdempotencyKey = crypto.randomUUID();
      const current = composerRequests.editSnapshot();
      const edit = current?.queueItemId === undefined ? undefined : current;
      const blocked = blockedCommand(
        content,
        edit ? "Finish editing the message first" : "Use the main composer for session controls",
        (name) => {
          const match = resolveCommand(name, commandScope(provider?.provider, provider));
          return match.kind !== "typed" && !(match.kind === "control" && match.word === "goal");
        },
      );
      if (blocked !== undefined) {
        forms.refuse(childHandle, blocked);
        return;
      }
      if (edit !== undefined || agent === undefined) {
        const refusal = blockedGoalCommand(
          content,
          edit !== undefined ? "editing" : "shared",
          provider,
        );
        if (refusal !== undefined) {
          forms.refuse(childHandle, refusal);
          return;
        }
      }
      const command =
        agent === undefined
          ? undefined
          : goalCommand(agent.bridge, sessionId, agent.id, content, provider);
      const key = edit?.rowKey ?? clientIdempotencyKey;
      const sentAt = instantOf(clock);
      const undoEdit =
        edit === undefined
          ? undefined
          : sentMessages.edit(key, content, sentAt, edit.queueItemId, clientIdempotencyKey);
      activeDraft.clear(draftKey);
      if (edit !== undefined) {
        composerRequests.publishEdit(undefined);
      } else if (command === undefined) {
        sentMessages.press({ key, content, sentAt });
      }
      mountedTranscript.perform("jumpToLatest", event.currentTarget.ownerDocument);
      forms.press(childHandle);
      void forms
        .sendOrderOf(childHandle)
        .after(async () => {
          if (command !== undefined) {
            const reply = await command();
            if (reply.status === "refused") {
              forms.returnRefused(
                childHandle,
                { store: activeDraft, key: draftKey },
                content,
                reply.refusal,
              );
            }
            return false;
          }
          const outcome = await dispatcher.steer({
            sessionId,
            childHandle,
            content,
            clientIdempotencyKey,
            ...(edit === undefined ? {} : { replacesQueueItemId: edit.queueItemId }),
          });
          if (outcome.kind !== "queued") return false;
          sentMessages.settle(key, outcome.response.queueItemId, clientIdempotencyKey);
          return outcome.response.state === "queued" || outcome.response.state === "admitted";
        })
        .catch((rejection: unknown) => {
          if (undoEdit === undefined) {
            sentMessages.release(new Set([key]));
          } else {
            undoEdit();
          }
          const refusal = steerSendFailedRefusal(rejection);
          forms.returnRefused(childHandle, { store: activeDraft, key: draftKey }, content, refusal);
          return false;
        })
        .then((accepted) => {
          if (accepted) onSteerQueued?.();
        });
    },
    [
      clock,
      agent,
      provider,
      activeDraft,
      sentMessages,
      composerRequests,
      draftKey,
      forms,
      sessionId,
      childHandle,
      dispatcher,
      onSteerQueued,
    ],
  );

  return (
    <form className="meridian-run-composer" onSubmit={onSubmit}>
      <div className="meridian-run-composer__row">
        <TextBox
          data-dismiss-full-width=""
          className="meridian-run-composer__body meridian-form__input"
          fieldClassName="meridian-form__text-area"
          aria-label={label}
          placeholder={`${label}…`}
          value={body}
          rows={1}
          onKeyDown={(event) => {
            if (event.defaultPrevented || event.nativeEvent.isComposing) return;
            if (
              !event.repeat &&
              isPlainEscape(event.nativeEvent) &&
              leaveMessageEdit(sessionStore)
            ) {
              event.preventDefault();
              event.stopPropagation();
            } else if (matchesSend(event.nativeEvent)) {
              event.preventDefault();
              if (!event.repeat) event.currentTarget.form?.requestSubmit();
            }
          }}
          // The child's own composer, so it grows as the composer's line does.
          maxRows={COMPOSER_DRAFT_MAX_ROWS}
          onChange={(event) => {
            activeDraft.write(draftKey, event.target.value);
          }}
        />
        {editing === undefined ? null : (
          <button type="button" onClick={() => leaveMessageEdit(sessionStore)}>
            Cancel edit
          </button>
        )}
        <SendIconButton type="submit" size="compact" isEmpty={body.trim().length === 0} />
      </div>
      {localRefusal === undefined ? null : (
        <InlineRefusal {...localRefusal} attempt={localRefusal} />
      )}
    </form>
  );
}
