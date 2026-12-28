// A waiting or historical edit owns a temporary composer. The session's original draft keeps
// receiving hand-backs, copies and service updates while the person edits another row.

import { useCallback, useEffect, useSyncExternalStore } from "react";

import type { SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { DraftStore, temporaryInput } from "#renderer/store/drafts.js";
import { pendingSaves, UnsavedDraft } from "#renderer/store/persistence/flush.js";
import type { MessageEdit } from "#renderer/store/session/composer-requests.js";
import { HeldValueKey, HeldValues } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ComposerStaging } from "../attachments/staging.js";
import { composerDraftKey } from "../draft-line/draft-key.js";
import type { DraftLineCaret } from "../draft-line/send/controller-contract.js";
import { ComposerHeldDraft } from "../held-draft/holder.js";
import { hasDraft, type SessionComposition } from "./useHeldDraft.js";

interface EditComposition extends SessionComposition {
  readonly draftStore: DraftStore;
}

const EDIT = new HeldValueKey<EditComposition>();

/** Serve requests against the regular draft and expose a separate editor while a row is open. */
export function useServeComposerRequests(
  sessionStore: SessionStore,
  draftStore: DraftStore,
  heldDraft: ComposerHeldDraft,
  sendNow: (queueItemId: string) => Promise<void>,
  lineCaret?: DraftLineCaret,
  staging?: ComposerStaging,
  draftKey: string = composerDraftKey(sessionStore.sessionId),
): EditComposition | undefined {
  const latestSendNow = useLatestRef(sendNow);
  const { composerRequests } = sessionStore;
  const current = useSyncExternalStore(composerRequests.subscribe, composerRequests.editSnapshot);
  const restoreCaret = useCallback(() => {
    lineCaret?.place(() =>
      composerRequests.editSnapshot() === undefined ? heldDraft.takeReturnedCaret() : undefined,
    );
  }, [composerRequests, heldDraft, lineCaret]);
  useEffect(() => {
    if (!current) restoreCaret();
  }, [current, restoreCaret]);
  useEffect(() => {
    return composerRequests.serve({
      hasAttachment: (id) => heldDraft.hasAttachment(id),
      hasDraft: () => hasDraft(heldDraft, staging),
      returnToDraft: async (handBack) => {
        if (handBack.unanswered?.confirmed === true) {
          return undefined;
        }
        const saved = heldDraft.restoreMessage(handBack);
        const owner = handBack.saveFailureOwner;
        if (owner?.signal.aborted) return await saved;
        if (handBack.append && composerRequests.editSnapshot() === undefined) {
          const end = draftStore.read(draftKey)?.text.length ?? 0;
          lineCaret?.place({ selectionStart: end, selectionEnd: end, textLength: end }, true);
        }
        if (handBack.attachmentEdit?.focus && composerRequests.editSnapshot() === undefined) {
          const caret = lineCaret?.read();
          if (caret) lineCaret?.place(caret);
        }
        if (handBack.caret !== undefined) restoreCaret();
        return await saved;
      },
      beginEdit: (edit) => {
        const held = new HeldValues();
        const editor = editComposition(held, draftKey, edit, staging);
        const original = { content: edit.content, ...editor.heldDraft.snapshot().extras };
        const retainedFiles = new Set(original.attachments);
        const pending = (): boolean =>
          (editor.staging?.snapshot().pending.length ?? 0) > 0 ||
          editor.staging?.picking !== undefined;
        let submitting = false;
        let left: boolean | undefined;
        let claimed = false;
        const finish = (discard: boolean): void => {
          // A view can leave before the service commits its cut. Releasing staged files or
          // restoring a copy here would race the service's own draft return.
          if (submitting) {
            left = discard;
            return;
          }
          if (discard) {
            if (staging !== undefined) editor.staging?.discardEdit(retainedFiles, staging);
            return;
          }
          if (staging !== undefined) {
            editor.staging?.transferTo(staging, edit.resend !== undefined && !claimed);
          }
          if (edit.resend !== undefined && !claimed) {
            const words = editor.draftStore.read(draftKey)?.text ?? "";
            const extras = editor.heldDraft.extrasFor(words);
            const saving = heldDraft
              .restoreMessage({ words, sent: editor.heldDraft.clearSent(extras) })
              .then((refusal) => {
                if (refusal) throw new UnsavedDraft(refusal.code);
              });
            void pendingSaves.writing(saving).catch(() => {
              // The draft owner keeps the unsaved words and its refusal for the next mount.
            });
          }
        };
        composerRequests.publishEdit({
          ...edit,
          held,
          // Returning to the original after submitting different words is a new draft.
          // Only explicit discard may give it up while the claim is unresolved.
          hasChanges: () => submitting || pending() || !editor.heldDraft.matches(original),
          beginResend: (message) => {
            submitting = true;
            const releaseFiles =
              staging && editor.staging?.holdResend(message.attachments ?? [], staging);
            return (serviceOwnsEdit) => {
              submitting = false;
              releaseFiles?.(serviceOwnsEdit);
              if (serviceOwnsEdit) {
                for (const id of message.attachments ?? []) retainedFiles.add(id);
              }
              claimed = serviceOwnsEdit && !pending() && editor.heldDraft.matches(message);
              if (left !== undefined) finish(left);
            };
          },
          finish,
        });
        const end = edit.content.length;
        lineCaret?.place({ selectionStart: end, selectionEnd: end, textLength: end });
      },
      sendNow: (queueItemId) => latestSendNow.current(queueItemId),
    });
  }, [
    composerRequests,
    draftStore,
    draftKey,
    heldDraft,
    latestSendNow,
    lineCaret,
    restoreCaret,
    staging,
  ]);
  return current === undefined
    ? undefined
    : editComposition(current.held, draftKey, current, staging);
}

function editComposition(
  held: HeldValues,
  draftKey: string,
  edit: MessageEdit,
  staging: ComposerStaging | undefined,
): EditComposition {
  return held.valueOf(EDIT, () => {
    const draftStore = new DraftStore({ maximumDraftCount: 1 });
    const heldDraft = new ComposerHeldDraft({ draftKey, draftStore });
    const { skills, outputSpeedForTurn, fileMentions, mentions } = edit.original;
    const agents = edit.queueItemId === undefined ? undefined : edit.original.agents;
    const workspaceId = edit.queueItemId === undefined ? undefined : edit.original.workspaceId;
    const attachments = edit.attachments.map((file) => file.artifactId);
    const extras: SessionDraftExtras = {
      ...(attachments.length === 0 ? {} : { attachments }),
      ...(workspaceId === undefined ? {} : { workspaceId }),
      ...(skills === undefined ? {} : { skills }),
      ...(agents === undefined ? {} : { agents }),
      ...(mentions === undefined ? {} : { mentions }),
      ...(fileMentions === undefined ? {} : { fileMentions }),
      ...(outputSpeedForTurn === undefined ? {} : { outputSpeedForTurn }),
    };
    temporaryInput(held).draft = () => draftStore.read(draftKey)?.text;
    draftStore.write(draftKey, edit.content);
    heldDraft.replaceExtras(
      extras,
      edit.attachments,
      edit.queueItemId === undefined ? undefined : edit.callFormByPick,
    );
    return { draftStore, heldDraft, staging: staging?.forEdit(heldDraft) };
  });
}
