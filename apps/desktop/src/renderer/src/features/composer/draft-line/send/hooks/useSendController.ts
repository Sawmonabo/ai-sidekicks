// Builds the send controller for one session's composer, so `SendButton.tsx` only renders.
//
// A press takes what the draft holds, its words, its staged files, the files still copying and
// its skill picks, and makes it the message at once: the message's row lands in the transcript
// under the key its request carries, and the draft holds the next message from then on, so words
// typed while a file copies stay in it and a second press sends them as their own message. The
// session's messages leave for the service in press order (`send-order.ts`), each once the one
// before it has settled and its own files have copied, and the row settles under its key once the
// service has it. A message that fails comes back whole into its session's draft, ahead of anything
// typed since, with the caret where it stood, and one line in the transcript says why; a refused
// write back says so on that line. Sent while the draft edits a waiting message, it replaces that
// message in place under the row's own key, with the message's own files, and the draft gets back
// what it held before the edit; refused, the row goes back to its words and the edit's words to
// the draft. A send handed off, a message or a console word alike, pins the follow of the
// transcript mounted in this composer's window.
//
// A console command keeps its line until it acts, so its run holds the in-flight latch, claimed
// under `(bridge, visitOperationKey(draftKey, visit, operation))` before the await and released in
// `finally`, and the `sending` status. One whose answer comes after its line cleared draws that
// answer's line once it comes, held for its session. The visit (`useSettlementIdentities.ts`) is
// carried by the latch claim, the attempt register and the settlement identity, so a return to an
// earlier session does not find a latch held by a parked call. The history walk is held here, and
// the unsent body lives only in the supplied `DraftStore`.

import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useCallback, useContext, useMemo } from "react";

import type { AgentQueueItemCreateRequest, QueueItemId } from "@ai-sidekicks/contracts/run/queue";
import type { SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";

import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { mountedTranscript } from "#renderer/registries/transcript/registry.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { CALL_REJECTED_FALLBACK } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { composerDraftKey } from "../../draft-key.js";
import { blockedGoalCommand } from "#renderer/features/composer/command-list/goal.js";
import { blockedCommand } from "#renderer/features/composer/command-list/console/recognizer.js";
import type { DraftEdit } from "#renderer/store/session/composer-requests.js";
import type { ComposerTarget } from "#renderer/features/composer/target.js";
import { useComposerActState } from "../../hooks/useComposerActState.js";
import { useSettlementIdentities } from "../../hooks/useSettlementIdentities.js";
import { composerRefusal, DAEMON_REFUSAL_ORIGIN } from "../refusals.js";
import { visitOperationKey, type ComposerSettlementIdentity } from "../settlement.js";
import { carriesNothing, ComposerSendRouter, type ComposerSendExtras } from "../router.js";
import { deliverMessage, instantOf, sentContent, sentFiles } from "../delivery.js";
import { readSendReceipts } from "../dispatch.js";
import {
  answerRequest,
  useQuestionForMessage,
  useQuestionAccess,
} from "#renderer/features/composer/question-card/QueuedQuestions.js";
import { selectStandingEvents } from "#renderer/store/session/selectors.js";
import { readSlashCommandName } from "#renderer/features/composer/slash-command-syntax.js";
import {
  leadBindingSequence,
  leadChangeFor,
} from "#renderer/features/composer/chips/lead-change.js";
import { hasMissingFiles } from "#renderer/features/composer/held-draft/files.js";
import type { SendController, SendControllerDependencies } from "../controller-contract.js";

/** Build the controller for one session's composer. */
export function useSendController(dependencies: SendControllerDependencies): SendController {
  const {
    bridge,
    calls,
    readTarget,
    draftStore,
    heldDraft,
    sessionStore,
    staging,
    waitForProject,
    clock,
    lineCaret,
    commandExecutor,
    recognizeConsoleCommand,
  } = dependencies;
  const answering = useQuestionForMessage();
  const access = useQuestionAccess();
  const lock = useLatestRef(useConversationLock());
  const isBlocked = useCallback(
    () =>
      lock.current !== undefined ||
      leadChangeFor(sessionStore).snapshot().isWriting ||
      hasMissingFiles(heldDraft.snapshot()),
    [heldDraft, lock, sessionStore],
  );
  const sections = useContext(ProviderSectionsContext)?.state;
  const router = useMemo(
    () =>
      new ComposerSendRouter({
        calls,
        ...(recognizeConsoleCommand === undefined ? {} : { recognizeConsoleCommand }),
      }),
    [calls, recognizeConsoleCommand],
  );
  // Claimed before the await and released in `finally`, so every settlement releases the round
  // on one path.
  const operationLatch = useGenerationLatch();
  const ownerDocument = useOwnerWindow().document;

  const draftKey = composerDraftKey(sessionStore.sessionId);
  // Which stay at this session the composer is on, and the newest attempt of each act.
  const {
    visit,
    issue: issueSettlementIdentity,
    isCurrent,
  } = useSettlementIdentities(bridge, draftKey);
  // What the button renders while an act travels, held under the draft it was issued from.
  const { readings, publishStatus, settle, clearSentDraft, postLateRefusal, dismissLateRefusal } =
    useComposerActState(bridge, draftKey, draftStore, sessionStore.composerRequests, isCurrent);

  // A send handed off from this visit takes its window's transcript to the bottom and pins the
  // follow there. A late settlement leaves the session now in view where its reader is, and a
  // window with no transcript mounted has no follow to pin, so the holder's refusal says nothing.
  const pinFollow = useCallback(
    (identity: ComposerSettlementIdentity) => {
      if (isCurrent(identity)) {
        mountedTranscript.perform("jumpToLatest", ownerDocument);
      }
    },
    [isCurrent, ownerDocument],
  );

  // Read at press time rather than subscribed: nothing here renders the text.
  const readDraftText = useCallback(
    () => draftStore.read(draftKey)?.text ?? "",
    [draftStore, draftKey],
  );

  // A message leaves the draft at the press: its row lands under its key, what it carries leaves
  // the draft, which holds the next message from then on, and its request leaves for the service
  // once every message pressed before it has settled and the files it was pressed with have copied.
  const sendMessage = useCallback(
    async (
      body: string,
      request: AgentQueueItemCreateRequest,
      draftExtras: SessionDraftExtras,
      retryRowKey?: string,
    ): Promise<void> => {
      const identity = issueSettlementIdentity("send");
      const caret = lineCaret.read();
      const { sentMessages, composerRequests } = sessionStore;
      const editing = composerRequests.editSnapshot();
      const edit = editing?.queueItemId === undefined ? undefined : editing;
      const sentAt = instantOf(clock);
      const copies = staging?.takePending() ?? [];
      const key = edit?.rowKey ?? retryRowKey ?? request.clientIdempotencyKey;
      if (retryRowKey !== undefined) {
        sentMessages.dismiss(request.clientIdempotencyKey);
      }
      const undoEdit =
        request.replacesQueueItemId === undefined
          ? undefined
          : sentMessages.edit(
              key,
              body,
              sentAt,
              request.replacesQueueItemId,
              request.clientIdempotencyKey,
              request.fileMentions,
            );
      draftStore.clear(draftKey);
      const taken = heldDraft.clearSent(draftExtras, request.to);
      if (edit !== undefined) {
        composerRequests.publishEdit(undefined);
      }
      const files = sentFiles(taken.files, copies);
      if (undoEdit === undefined) {
        sentMessages.press({
          key,
          ...sentContent(body, request.fileMentions),
          sentAt,
          ...(files.length === 0 ? {} : { files }),
        });
      } else if (files.length > 0) {
        sentMessages.showFiles(key, files);
      }
      pinFollow(identity);
      await deliverMessage({
        sessionStore,
        request,
        draftWords: body,
        key,
        copies,
        taken,
        staging,
        caret,
        undoEdit,
        clock,
        router,
        ...(waitForProject === undefined ? {} : { ready: waitForProject }),
        providerName: (provider) =>
          sections?.status === "served"
            ? sections.sections.find((section) => section.provider === provider)?.name
            : undefined,
        accepted: () => {
          settle(identity, undefined);
        },
        refused: () => {
          settle(identity, undefined);
        },
      });
    },
    [
      router,
      draftKey,
      draftStore,
      heldDraft,
      sessionStore,
      staging,
      sections,
      clock,
      lineCaret,
      waitForProject,
      issueSettlementIdentity,
      pinFollow,
      settle,
    ],
  );

  // A console command keeps its line until it acts, so a second press while it runs is silent.
  const runCommand = useCallback(
    async (
      body: string,
      commandName: string,
      extras: SessionDraftExtras,
      target: ComposerTarget,
    ): Promise<void> => {
      const latchKey = visitOperationKey(draftKey, visit, "send");
      const claim = operationLatch.claim(bridge, latchKey);
      if (claim === undefined) {
        return;
      }
      publishStatus("sending");
      const identity = issueSettlementIdentity("send");
      try {
        if (commandExecutor === undefined) {
          settle(identity, composerRefusal("command-unexecutable", `Couldn't run /${commandName}`));
          return;
        }
        const line = draftStore.read(draftKey);
        const picks = heldDraft.snapshot().extras;
        const previous = heldDraft.unansweredWorkflow;
        const settled = await commandExecutor({
          commandName,
          text: body.trim(),
          ...(previous && previous.entry === line ? { unansweredWorkflow: previous.request } : {}),
        });
        if (line && draftStore.read(draftKey) === line) {
          heldDraft.unansweredWorkflow =
            settled.status === "refused" && settled.unansweredWorkflow
              ? { entry: line, request: settled.unansweredWorkflow }
              : undefined;
        }
        switch (settled.status) {
          case "refused":
            // Kept: the text is what the person would otherwise retype.
            settle(identity, settled.refusal);
            return;
          case "not-run":
            // Kept too: the command reads its arguments off this line.
            settle(identity, undefined);
            return;
          case "applied":
            // A command never composes into a message: the line clears because the act
            // happened, on the same terms as a message's.
            if (draftStore.read(draftKey) === line) {
              clearSentDraft(identity, draftKey);
            }
            settle(identity, undefined);
            pinFollow(identity);
            // Drawn after the clear and the settlement above, which would otherwise wipe it.
            void settled.lateRefusal?.then((lateRefusal) => {
              if (lateRefusal !== undefined) {
                postLateRefusal(lateRefusal);
              }
            });
            return;
          case "compose":
          case "send-as-typed": {
            // A line its command did not act on goes out untrimmed, as any other message does.
            settle(identity, undefined);
            if (
              !isCurrent(identity) ||
              draftStore.read(draftKey) !== line ||
              heldDraft.snapshot().extras !== picks ||
              sessionStore.composerRequests.editSnapshot() !== undefined ||
              isBlocked() ||
              staging?.picking !== undefined
            ) {
              return;
            }
            // An @mention inside a command is never the address of the typed line.
            const message = router.resolveAsTyped(body, target, extras);
            if (message.outcome === "refused") {
              settle(identity, message.refusal);
              return;
            }
            const request =
              settled.status === "compose"
                ? { ...message.request, content: settled.content }
                : message.request;
            await sendMessage(body, request, extras);
            return;
          }
        }
      } catch (rejection) {
        // A command's run rejected in its own words; the text stays in the line.
        settle(
          identity,
          normalizeWireRejection(DAEMON_REFUSAL_ORIGIN, rejection, CALL_REJECTED_FALLBACK),
        );
      } finally {
        // Releases the round this act claimed even after a switch of session; the reading is
        // published through this draft's publisher, so it lands only while the draft is current.
        claim.settle(() => {
          publishStatus("idle");
        });
        claim.release();
      }
    },
    [
      bridge,
      router,
      isBlocked,
      draftKey,
      visit,
      draftStore,
      heldDraft,
      sessionStore,
      staging,
      isCurrent,
      clearSentDraft,
      commandExecutor,
      issueSettlementIdentity,
      operationLatch,
      pinFollow,
      postLateRefusal,
      publishStatus,
      sendMessage,
      settle,
    ],
  );

  const send = useCallback(async () => {
    if (isBlocked()) {
      return;
    }
    // A completed switch can change a slash word's meaning while picking files
    // or checking earlier receipts, even if the same provider is selected again.
    const commandTarget =
      (staging?.picking !== undefined || heldDraft.unanswered.length > 0) &&
      readSlashCommandName(readDraftText())
        ? readTarget()
        : undefined;
    const bindingSequence = (target: ComposerTarget) =>
      leadBindingSequence(selectStandingEvents(sessionStore.snapshot()), target.agentId);
    const beforeSwitch = commandTarget && bindingSequence(commandTarget);
    const beforeWrite = commandTarget && leadChangeFor(sessionStore).snapshot();
    if (staging?.picking !== undefined) {
      const before = draftStore.read(draftKey);
      const editing = sessionStore.composerRequests.editSnapshot();
      if (
        !(await staging.picking) ||
        draftStore.read(draftKey) !== before ||
        sessionStore.composerRequests.editSnapshot() !== editing ||
        isBlocked()
      ) {
        return;
      }
    }
    // The saved line may combine several unanswered presses and newer text. Reconcile the
    // original keys before a retry can submit any of that line a second time.
    const unanswered = heldDraft.unanswered;
    if (unanswered.length > 0) {
      const claim = operationLatch.claim(bridge, visitOperationKey(draftKey, visit, "send"));
      if (claim === undefined) {
        return;
      }
      const previous = draftStore.read(draftKey);
      const picks = heldDraft.snapshot().extras;
      const pending = staging?.snapshot().pending;
      const editing = sessionStore.composerRequests.editSnapshot();
      const identity = issueSettlementIdentity("send");
      publishStatus("sending");
      try {
        const { confirmed, refusal } = await readSendReceipts(bridge, unanswered);
        if (!claim.isCurrent || !isCurrent(identity)) {
          return;
        }
        const unchanged =
          draftStore.read(draftKey) === previous &&
          heldDraft.snapshot().extras === picks &&
          pending === staging?.snapshot().pending &&
          sessionStore.composerRequests.editSnapshot() === editing;
        sessionStore.sentMessages.confirm(confirmed);
        if (refusal) {
          settle(identity, refusal);
          return;
        }
        if (!unchanged || isBlocked() || staging?.picking !== undefined) {
          return;
        }
      } finally {
        claim.settle(() => publishStatus("idle"));
        claim.release();
      }
    }
    // What the draft holds at the press is the message: its words, the files staged and still
    // copying, and the skill picks. A press on a draft that holds nothing sends nothing.
    const body = readDraftText();
    const copies = staging?.snapshot().pending ?? [];
    const edit = sessionStore.composerRequests.editSnapshot();
    // Editing a message cannot also change its conversation settings.
    if (edit !== undefined) {
      const provider = readTarget().providerName;
      const refusal =
        (recognizeConsoleCommand &&
          blockedCommand(body, "Finish editing the message first", recognizeConsoleCommand)) ??
        blockedGoalCommand(
          body,
          "editing",
          sections?.status === "served"
            ? sections.sections.find((section) => section.provider === provider)
            : undefined,
        );
      if (refusal !== undefined) {
        settle(issueSettlementIdentity("send"), refusal);
        return;
      }
    }
    if (edit?.resend !== undefined) {
      if (copies.length > 0) {
        const results = await Promise.all(copies.map((copy) => copy.copy));
        if (
          isBlocked() ||
          results.some(
            (result) => !result?.length || result.some((part) => part.status !== "staged"),
          ) ||
          sessionStore.composerRequests.editSnapshot() !== edit ||
          readDraftText() !== body ||
          (staging?.snapshot().pending.length ?? 0) > 0
        ) {
          return;
        }
      }
      const {
        workspaceId: _workspace,
        agents: _agents,
        recipients,
        ...extras
      } = heldDraft.extrasFor(body);
      if (recipients?.length) {
        settle(
          issueSettlementIdentity("send"),
          composerRefusal("stale-session", "Send failed · An edit can’t change the recipient"),
        );
        return;
      }
      if (!carriesNothing(body, extras)) {
        await edit.resend({ content: body, ...extras });
      }
      return;
    }
    const draftExtras = heldDraft.extrasFor(body);
    const target = readTarget();
    // A returned message already has a destination and an effect, even if its slash
    // word now names a command. Ask for that receipt before resolving a new press.
    const retry =
      copies.length === 0 && edit === undefined
        ? heldDraft.unansweredRetry(target.sessionId)
        : undefined;
    if (retry !== undefined && !("childHandle" in retry.request)) {
      await sendMessage(body, retry.request, draftExtras, retry.rowKey);
      return;
    }
    if (
      commandTarget &&
      edit === undefined &&
      !draftExtras.recipients?.length &&
      heldDraft.unansweredWorkflow?.entry !== draftStore.read(draftKey) &&
      (commandTarget.agentId !== target.agentId ||
        commandTarget.providerName !== target.providerName ||
        beforeSwitch !== bindingSequence(target) ||
        beforeWrite !== leadChangeFor(sessionStore).snapshot())
    ) {
      settle(
        issueSettlementIdentity("send"),
        composerRefusal(
          "stale-session",
          "Session settings changed · Check the command and send again",
        ),
      );
      return;
    }
    const extras = extrasWithEdit(draftExtras, edit);
    // Where the composer is addressed at the press is where this message goes.
    const resolution =
      edit !== undefined && (!carriesNothing(body, extras) || copies.length > 0)
        ? router.resolveAsTyped(body, target, extras)
        : router.resolve(body, target, extras);
    switch (resolution.outcome) {
      case "console-command":
        await runCommand(body, resolution.commandName, draftExtras, target);
        return;
      case "refused":
        settle(issueSettlementIdentity("send"), resolution.refusal);
        return;
      case "empty": {
        // Only a file still copying makes a press with no words a message.
        if (copies.length === 0) {
          return;
        }
        const message = router.resolveAsTyped(body, target, extras);
        if (message.outcome === "refused") {
          settle(issueSettlementIdentity("send"), message.refusal);
          return;
        }
        await sendMessage(body, message.request, draftExtras);
        return;
      }
      case "queue": {
        const directed =
          edit === undefined &&
          resolution.request.to === undefined &&
          answering !== undefined &&
          body.trim().length > 0;
        if (directed && !access?.current()) return;
        const request = directed
          ? answerRequest(answering, resolution.request)
          : resolution.request;
        await sendMessage(request.content, request, draftExtras);
        return;
      }
    }
  }, [
    answering,
    access,
    isBlocked,
    bridge,
    draftKey,
    draftStore,
    visit,
    operationLatch,
    publishStatus,
    isCurrent,
    heldDraft,
    staging,
    sessionStore,
    router,
    readTarget,
    readDraftText,
    recognizeConsoleCommand,
    sections,
    runCommand,
    sendMessage,
    settle,
    issueSettlementIdentity,
  ]);

  return {
    readings,
    send,
    dismissLateRefusal,
  };
}

/**
 * What rides with a message's words: the draft's extras and, for an edit of a waiting message, the
 * item it replaces. The draft already holds the chips the person chose to keep.
 */
function extrasWithEdit(
  extras: SessionDraftExtras,
  edit: DraftEdit | undefined,
): ComposerSendExtras {
  if (edit?.queueItemId === undefined) {
    return extras;
  }
  return {
    ...extras,
    replacesQueueItemId: heldIdAsWireId<QueueItemId>(edit.queueItemId),
  };
}
