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
import type { AgentChildRunSteerRequest } from "@ai-sidekicks/contracts/run/children";
import { readSendReceipts } from "../../draft-line/send/dispatch.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { mountedTranscript } from "#renderer/registries/transcript/registry.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { DraftStore } from "#renderer/store/drafts.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { Clock } from "#renderer/lib/clock.js";
import { blockedGoalCommand, goalCommand } from "../../command-list/goal.js";
import { blockedSecondaryCommand } from "../../command-list/console/recognizer.js";
import { instantOf } from "../../draft-line/send/delivery.js";
import { leaveMessageEdit } from "../../draft-line/returned-words.js";
import { STEER_FORMS, SteerForms } from "../forms.js";
import { steerSendFailedRefusal } from "../refusals.js";
import { SendIconButton } from "../../components/SendIconButton.js";
import { COMPOSER_DRAFT_MAX_ROWS } from "../../bounds.js";
import { steerDraftKey } from "../../draft-line/draft-key.js";
import { useDraftInput } from "../../draft-line/hooks/useDraftInput.js";
import type { DraftLineCaret } from "../../draft-line/send/controller-contract.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";
import { useComposerDraftText } from "../../hooks/useComposerDraftText.js";
import type { RunControlDispatcher } from "../../run/controls/services/dispatch.js";

import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";
import { isPlainEscape } from "#renderer/lib/editable-target.js";
import "./SteerBox.css";

/** The child the box steers, the dispatcher and where the box keeps its draft and pending sends. */
export interface SteerBoxProps {
  readonly bridge: PlatformBridge;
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
  readonly heldDraft: ComposerHeldDraft;
  readonly lineCaret?: DraftLineCaret;
  readonly editor?: DraftStore | undefined;
}

/** The box that sends a steer to one child. */
export function SteerBox(props: SteerBoxProps): React.JSX.Element {
  const { sessionStore, childHandle, agentName, agent, dispatcher, draftStore, clock, provider } =
    props;
  const { onSteerQueued, heldDraft, lineCaret, bridge } = props;
  const { sessionId, heldValues, sentMessages, composerRequests } = sessionStore;
  const matchesSend = useLocalKeybinding("composer.send");
  const label = agentName === null ? "Steer" : `Steer ${agentName}`;
  const editing = useSyncExternalStore(composerRequests.subscribe, composerRequests.editSnapshot);
  const draftKey = steerDraftKey(sessionId, childHandle);
  const receiptReads = useReadScope(heldDraft, draftKey);
  const activeDraft = props.editor ?? draftStore;
  const input = useDraftInput(activeDraft, draftKey);
  const { text: body } = useComposerDraftText(activeDraft, draftKey);
  const forms = heldValues.valueOf(STEER_FORMS, () => new SteerForms());
  const localRefusal = useSyncExternalStore(forms.subscribe, () => forms.refusalOf(childHandle));

  const onSubmit = useCallback(
    async (event: React.FormEvent<HTMLFormElement>) => {
      event.preventDefault();
      const owner = event.currentTarget.ownerDocument;
      const current = composerRequests.editSnapshot();
      const awaiting = current === undefined ? heldDraft.unanswered : [];
      if (awaiting.length > 0) {
        const entry = activeDraft.read(draftKey);
        const round = receiptReads.openRound();
        const { confirmed, refusal } = await readSendReceipts(bridge, awaiting, {
          signal: round.signal,
        });
        if (!round.isCurrent) return;
        const unchanged =
          activeDraft.read(draftKey) === entry && composerRequests.editSnapshot() === current;
        sentMessages.confirm(confirmed);
        if (refusal) {
          forms.refuse(childHandle, refusal);
          return;
        }
        if (!unchanged) return;
      }
      // Read from the draft at the press, not this render, so a second press before the next
      // render finds the box already empty rather than sending the same words again.
      const content = activeDraft.read(draftKey)?.text ?? "";
      // An empty steer sends nothing and says nothing: Send is already dimmed.
      if (content.trim().length === 0) {
        return;
      }
      const retry =
        current === undefined ? heldDraft.unansweredRetry(sessionId, childHandle) : undefined;
      const prior = retry && "childHandle" in retry.request ? retry.request : undefined;
      const clientIdempotencyKey = prior?.clientIdempotencyKey ?? crypto.randomUUID();
      const edit = current?.queueItemId === undefined ? undefined : current;
      const replacesQueueItemId = edit?.queueItemId ?? prior?.replacesQueueItemId;
      // The original steer stays a message even if its slash word now names a command.
      if (!prior) {
        const blocked = blockedSecondaryCommand(
          content,
          provider,
          edit ? "Finish editing the message first" : "Use the main composer for session controls",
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
      }
      const command =
        prior || agent === undefined
          ? undefined
          : goalCommand(agent.bridge, sessionStore, agent.id, content, provider);
      const key = edit?.rowKey ?? retry?.rowKey ?? clientIdempotencyKey;
      let sending: AgentChildRunSteerRequest | undefined;
      const sentAt = instantOf(clock);
      const caret = lineCaret?.read();
      if (!command)
        sentMessages.rememberPress(clientIdempotencyKey, { caret, callFormByPick: new Map() });
      const undoEdit =
        replacesQueueItemId === undefined
          ? undefined
          : sentMessages.edit(key, content, sentAt, replacesQueueItemId, clientIdempotencyKey);
      activeDraft.clear(draftKey);
      if (edit !== undefined) {
        composerRequests.publishEdit(undefined);
      } else {
        heldDraft.clearSent({});
        if (!command && !undoEdit) sentMessages.press({ key, content, sentAt });
      }
      mountedTranscript.perform("jumpToLatest", owner);
      forms.press(childHandle);
      void forms
        .sendOrderOf(childHandle)
        .after(async () => {
          if (command !== undefined) {
            const reply = await command();
            if (reply.status === "refused") {
              forms.refuse(childHandle, reply.refusal);
              void heldDraft.restoreMessage({ words: content, ...(caret ? { caret } : {}) });
            }
            return false;
          }
          const outcome = await dispatcher.steer(
            prior ?? {
              sessionId,
              childHandle,
              content,
              clientIdempotencyKey,
              ...(edit === undefined ? {} : { replacesQueueItemId: edit.queueItemId }),
            },
            (wire) => {
              sending = wire;
            },
          );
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
          const { refusal, unanswered } = steerSendFailedRefusal(rejection);
          const pending =
            sending && unanswered
              ? sentMessages.awaitConfirmation(sending, key, () => {
                  if (forms.refusalOf(childHandle) === refusal) forms.press(childHandle);
                })
              : undefined;
          if (!pending) sentMessages.forgetPress(clientIdempotencyKey);
          forms.refuse(childHandle, refusal);
          void heldDraft.restoreMessage({
            words: content,
            ...(caret ? { caret } : {}),
            ...(pending ? { unanswered: pending } : {}),
          });
          return false;
        })
        .then((accepted) => {
          if (accepted) onSteerQueued?.();
        });
    },
    [
      clock,
      bridge,
      agent,
      provider,
      activeDraft,
      heldDraft,
      receiptReads,
      lineCaret,
      sentMessages,
      composerRequests,
      draftKey,
      forms,
      sessionId,
      sessionStore,
      childHandle,
      dispatcher,
      onSteerQueued,
    ],
  );

  return (
    <form className="meridian-run-composer" onSubmit={(event) => void onSubmit(event)}>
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
          {...input}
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
