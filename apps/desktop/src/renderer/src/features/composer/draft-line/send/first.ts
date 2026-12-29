import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { SessionStore } from "#renderer/store/session/store.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { Clock } from "#renderer/lib/clock.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import type { DraftComposerProps, DraftView } from "#renderer/registries/composer/registry.js";
import { CALL_REJECTED_FALLBACK } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { SentMessages } from "#renderer/store/session/sent-messages.js";
import { ComposerStaging } from "../../attachments/staging.js";
import { firstLineCommand } from "../../command-list/console/executor.js";
import { ComposerHeldDraft } from "../../held-draft/holder.js";
import { hasDraft, sessionComposition } from "../../hooks/useHeldDraft.js";
import { composerDraftKey } from "../draft-key.js";
import { returnWordsToDraft } from "../returned-words.js";
import type { DraftLineCaret } from "./controller-contract.js";
import { deliverMessage, instantOf, sentContent, sentFiles } from "./delivery.js";
import { sendCallsOver } from "./dispatch.js";
import { DAEMON_REFUSAL_ORIGIN, sendFailedLabel } from "./refusals.js";
import { carriesNothing, ComposerSendRouter } from "./router.js";

/** The box and conversation of one pick, before a session store exists. */
export interface FirstComposition {
  readonly heldDraft: ComposerHeldDraft;
  readonly staging: ComposerStaging;
  readonly messages: SentMessages;
}

const FIRST_COMPOSITION = new HeldValueKey<FirstComposition>();

/** Read the picked view without creating a draft for an unknown address. */
export function firstComposition(view: DraftView): FirstComposition | undefined {
  const { draftStore, draftId } = view;
  const values = draftStore.peekNewSession(draftId);
  if (!values) return undefined;
  return values.valueOf(FIRST_COMPOSITION, () => {
    const heldDraft = new ComposerHeldDraft({ draftStore, draftKey: draftId });
    const staging = new ComposerStaging(undefined, heldDraft, () => crypto.randomUUID());
    const messages = new SentMessages();
    const input = temporaryInput(values);
    input.isSending = () => messages.isSending;
    input.hasChanges = () =>
      hasDraft(heldDraft, staging) || messages.snapshot().some((row) => row.kind === "sent");
    return { heldDraft, staging, messages };
  });
}

/** A clone can create the session while the person is still composing the first message. */
export function promoteDraft(
  view: DraftView,
  bridge: PlatformBridge,
  sessionStore: SessionStore,
  clock: Clock,
): void {
  const composition = firstComposition(view);
  if (composition === undefined) {
    return;
  }
  const { draftStore, draftId } = view;
  const newer = draftStore.read(draftId);
  const session = sessionComposition(bridge, sessionStore, draftStore, clock);
  if (newer !== undefined) {
    const key = composerDraftKey(sessionStore.sessionId);
    returnWordsToDraft(draftStore, key, newer.text);
    draftStore.carrySelection(newer, draftStore.read(key));
    composition.heldDraft.transferPicksTo(session.heldDraft, newer.text);
  }
  if (session.staging !== undefined) {
    composition.staging.transferTo(session.staging);
  }
  draftStore.discardNewSession(draftId);
}

/** Transfer the row and reserve its queue position before the session screen takes over. */
export async function sendFirstMessage(
  props: DraftComposerProps,
  composition: FirstComposition,
  lineCaret: DraftLineCaret,
  clock: Clock,
  providerSection: (provider: string) => ProviderSection | undefined,
): Promise<void> {
  const providerName = (provider: string): string | undefined => providerSection(provider)?.name;
  const { start, draftStore, draftId, bridge } = props;
  const { heldDraft, staging, messages } = composition;
  const line = draftStore.read(draftId);
  if (
    staging.picking !== undefined &&
    (!(await staging.picking) || draftStore.read(draftId) !== line)
  ) {
    return;
  }
  if (
    messages.snapshot().some((entry) => entry.kind === "sent") ||
    firstComposition(props) !== composition
  ) {
    return;
  }
  const content = line?.text ?? "";
  const extras = heldDraft.extrasFor(content);
  if (carriesNothing(content, extras) && staging.snapshot().pending.length === 0) {
    return;
  }
  if (start === undefined) {
    props.chooseModel?.();
    return;
  }
  const router = new ComposerSendRouter({ calls: sendCallsOver(bridge) });
  const prepared = router.prepareMessage(content, extras);
  if (prepared.outcome === "refused") {
    messages.fail({
      key: crypto.randomUUID(),
      label: prepared.refusal.detail,
      failedAt: instantOf(clock),
      afterEventId: undefined,
    });
    return;
  }
  const key = prepared.request.clientIdempotencyKey;
  const caret = lineCaret.read();
  const copies = staging.takePending();
  draftStore.clear(draftId);
  const taken = heldDraft.clearSent(extras, prepared.request.to);
  const row = {
    key,
    ...sentContent(content, prepared.request.fileMentions),
    sentAt: instantOf(clock),
    files: sentFiles(taken.files, copies),
  };
  messages.press(row);
  let delivery: Promise<void> | undefined;
  const ready: ReturnType<typeof start> = start((sessionStore, agentId, provider) => {
    const selectedProvider = props.providerName ?? provider;
    const sessionId = heldIdAsWireId<SessionId>(sessionStore.sessionId);
    const session = sessionComposition(bridge, sessionStore, draftStore, clock);
    sessionStore.sentMessages.press(row);
    promoteDraft(props, bridge, sessionStore, clock);
    delivery = deliverMessage({
      sessionStore,
      clock,
      key,
      request: { ...prepared.request, sessionId },
      copies,
      taken,
      caret,
      router,
      staging: session.staging,
      ready: () => ready,
      command: firstLineCommand(
        bridge,
        sessionId,
        content,
        // The create reply names the lead before its standing events reach the store.
        { agentId, providerName: selectedProvider },
        { frameStore: props.frameStore, sessionStore },
        providerSection(selectedProvider),
      ),
      providerName,
    });
  }).catch((rejection: unknown) => ({
    status: "refused" as const,
    refusal: normalizeWireRejection(DAEMON_REFUSAL_ORIGIN, rejection, CALL_REJECTED_FALLBACK),
  }));
  const result = await ready;
  if (delivery !== undefined) {
    await delivery;
  } else if (result.status === "refused" && firstComposition(props) === composition) {
    const { refusal } = result;
    messages.fail({
      key,
      label: sendFailedLabel(
        refusal,
        refusal.provider === undefined ? undefined : providerName(refusal.provider),
      ),
      failedAt: instantOf(clock),
      afterEventId: undefined,
      ...(refusal.folder === undefined ? {} : { folder: refusal.folder }),
    });
    staging.restore(copies);
    await heldDraft.restoreMessage({ words: content, sent: taken, ...(caret ? { caret } : {}) });
  }
}
