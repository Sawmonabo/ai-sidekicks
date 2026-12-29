// A child's steer box: a body typed for one child, sent as a message on that child's own queue.
//
// The box's text is a draft under the child's own key, and what it keeps beside it the session
// holds (`../forms.ts`), so a box turned to another child draws that child's text in the same
// render, a submit never sends text written for another one, and a new run of the same child keeps
// what is typed. Send takes the box's text, empties the box and sends, whether or not a turn is
// running, so the box is ready for the next steer at once; a child's steers leave in press order
// and none is refused here. What a sent steer says, waiting or not delivered, reads on its own row
// in the child's flow, so the box keeps no record of it. A steer the service refuses outright never
// reached the queue: new messages return to the draft, while a replacement keeps its own
// editor and the identity of the queued row it was meant to replace.

import { useCallback, useSyncExternalStore } from "react";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { Sha256Hex } from "@ai-sidekicks/contracts/release-manifest";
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
import { steerFormsFor } from "../forms.js";
import { steerSendFailedRefusal, unconfirmedSteer } from "../refusals.js";
import { SendIconButton } from "../../components/SendIconButton.js";
import { COMPOSER_DRAFT_MAX_ROWS } from "../../bounds.js";
import { steerDraftKey } from "../../draft-line/draft-key.js";
import { useDraftInput } from "../../draft-line/hooks/useDraftInput.js";
import type { DraftLineCaret } from "../../draft-line/send/controller-contract.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";
import type { RunControlDispatcher } from "../../run/controls/services/dispatch.js";

import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";
import { isPlainEscape } from "#renderer/lib/editable-target.js";
import "./SteerBox.css";

/** The child the box steers, the dispatcher and where the box keeps its draft and pending sends. */
export interface SteerBoxProps {
  /** A draft can outlive the ability to send it. */
  readonly canSteer: boolean;
  readonly bridge: PlatformBridge;
  readonly sessionStore: SessionStore;
  readonly clock: Clock;
  /** The daemon's handle for the child the box steers. */
  readonly childHandle: string;
  readonly onSteerQueued?: (() => void) | undefined;
  /** A provider's own helper shares its parent's process and has no agent of its own. */
  readonly agent?:
    | {
        readonly id: string;
        readonly bridge: PlatformBridge;
        readonly providerId: ProviderId;
        readonly bindingRevision: Sha256Hex;
      }
    | undefined;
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
  const { onSteerQueued, heldDraft, lineCaret, bridge, canSteer } = props;
  const { sessionId, heldValues, sentMessages, composerRequests } = sessionStore;
  const matchesSend = useLocalKeybinding("composer.send");
  const label = agentName === null ? "Steer" : `Steer ${agentName}`;
  const editing = useSyncExternalStore(composerRequests.subscribe, composerRequests.editSnapshot);
  const draftKey = steerDraftKey(sessionId, childHandle);
  const receiptReads = useReadScope(heldDraft, draftKey);
  const activeDraft = props.editor ?? draftStore;
  const input = useDraftInput(activeDraft, draftKey);
  const forms = steerFormsFor(heldValues);
  const localRefusal = useSyncExternalStore(forms.subscribe, () => forms.refusalOf(childHandle));
  const returned = useSyncExternalStore(forms.subscribe, () => forms.nextEdit(childHandle));
  const resumeEdit = async (button: HTMLButtonElement): Promise<void> => {
    if (!returned || composerRequests.editSnapshot() !== undefined) return;
    const { edit, pending } = returned;
    if (pending) {
      const entry = draftStore.read(draftKey);
      const focus = button.ownerDocument.activeElement;
      const round = receiptReads.openRound();
      const { confirmed, refusal } = await readSendReceipts(bridge, [pending], {
        signal: round.signal,
      });
      sentMessages.confirm(confirmed);
      // A newer editor unmounts this button. A delayed reply can settle a receipt
      // but must never replace a newer draft or move focus away from another field.
      if (
        !round.isCurrent ||
        !button.isConnected ||
        button.ownerDocument.activeElement !== focus ||
        draftStore.read(draftKey) !== entry
      )
        return;
      if (refusal) {
        forms.refuse(childHandle, unconfirmedSteer(forms.refusalOf(childHandle)));
        return;
      }
    }
    if (composerRequests.editSnapshot() === undefined && forms.takeEdit(childHandle, edit)) {
      composerRequests.publishEdit(edit);
      input.fieldRef.current?.focus({ preventScroll: true });
    }
  };

  const onSubmit = useCallback(
    async (event: React.FormEvent<HTMLFormElement>) => {
      event.preventDefault();
      if (!canSteer) return;
      const owner = event.currentTarget.ownerDocument;
      const current = composerRequests.editSnapshot();
      if (current !== editing) return;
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
          forms.refuse(childHandle, unconfirmedSteer(forms.refusalOf(childHandle)));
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
        current === undefined
          ? heldDraft.unansweredRetry(sessionId, childHandle)
          : forms.retryOf(current, content);
      const prior = retry && "childHandle" in retry.request ? retry.request : undefined;
      const clientIdempotencyKey = prior?.clientIdempotencyKey ?? crypto.randomUUID();
      const edit = current?.queueItemId === undefined ? undefined : current;
      const setAside = edit === undefined ? undefined : draftStore.read(draftKey);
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
          : goalCommand(agent.bridge, sessionStore, agent.id, content, provider, agent);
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
      if (edit !== undefined) {
        composerRequests.suspendQueueEdit(edit);
      } else {
        activeDraft.clear(draftKey);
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
          edit?.finish(false);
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
                  if (edit && forms.takeEdit(childHandle, edit)) edit.finish(false);
                  if (forms.refusalOf(childHandle) === refusal) forms.press(childHandle);
                })
              : undefined;
          if (!pending) sentMessages.forgetPress(clientIdempotencyKey);
          forms.refuse(childHandle, refusal);
          if (edit !== undefined) {
            // The original item still owns its queue position. Never turn its edit into
            // a new message, or take the field back from a later draft or edit.
            if (
              !pending &&
              draftStore.read(draftKey) === setAside &&
              composerRequests.editSnapshot() === undefined
            )
              composerRequests.publishEdit(edit);
            else forms.keepEdit(childHandle, { edit, pending });
            return false;
          }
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
      canSteer,
      bridge,
      agent,
      provider,
      activeDraft,
      draftStore,
      editing,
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
          data-child-steer=""
          data-dismiss-full-width=""
          className="meridian-run-composer__body meridian-form__input"
          fieldClassName="meridian-form__text-area"
          aria-label={label}
          placeholder={`${label}…`}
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
              if (canSteer && !event.repeat) event.currentTarget.form?.requestSubmit();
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
        {canSteer ? (
          <SendIconButton type="submit" size="compact" isEmpty={input.value.trim().length === 0} />
        ) : null}
      </div>
      {returned && !editing ? (
        <button
          type="button"
          className="meridian-clickable-word"
          onClick={(event) => void resumeEdit(event.currentTarget)}
        >
          Resume edit
        </button>
      ) : null}
      {localRefusal !== undefined ? (
        <InlineRefusal {...localRefusal} attempt={localRefusal} />
      ) : !canSteer ? (
        <InlineRefusal
          code="steer-unavailable"
          detail="This Sidekick can’t receive messages right now"
          isQuiet
        />
      ) : null}
    </form>
  );
}
