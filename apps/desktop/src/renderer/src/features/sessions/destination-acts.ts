import { commandControlId, settingsRoute } from "#renderer/routing/readers.js";
import { signInRequests } from "#renderer/registries/screens/provider-settings.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import type { SessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { HeldValueKey, type HeldValues } from "#renderer/store/session/held-values.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { CloneStartView } from "./clone/view.js";
import type { NewSessionProject } from "./new-session/control-contract.js";

/** A pick held by the window that accepted it, including the draft state at that address. */
export type SessionDraft = {
  readonly draftId: string;
  readonly held: HeldValues;
} & DraftDestination;

/** An explicitly submitted clone, held until its own session exists. */
export type CloneDraft = Extract<SessionDraft, { isClone: true }>;

/** Open a session or a fresh draft. No project or draft content goes into the address. */
export function sessionDestinationActs(
  context: DestinationContext,
  startClone: (draft: CloneDraft) => void,
): SessionDestinations {
  const { frameStore, draftStore } = context;
  function hold(owner: WindowStore, draftId: string, destination: DraftDestination): void {
    const held = draftStore.newSession(draftId);
    const draft = { owner: new WeakRef(owner), draftId, held, ...destination };
    held.valueOf(DRAFT_DESTINATION, () => draft);
    if (draft.isClone) {
      startClone(draft);
    }
  }
  return {
    openProviderCommand: ({ provider, place }) =>
      frameStore.navigate(settingsRoute("providers", commandControlId(provider, place))),
    openProviderSignIn: (accountId) => signInRequests.open(frameStore, accountId),
    paneOpenRequests: frameStore.paneOpenRequests,
    openSession: (sessionId) => {
      frameStore.navigate({ kind: "session", sessionId });
    },
    openDraft: (project, text) => {
      const draftId = crypto.randomUUID();
      frameStore.navigate(
        { kind: "draft", draftId },
        {
          afterCommit: (owner) => {
            hold(owner, draftId, { isClone: false, project });
            if (text !== undefined) draftStore.write(draftId, text);
          },
        },
      );
    },
    openClone: (project, focus) => {
      // Git already has this project. Even a refused navigation must keep its session start.
      const draftId = crypto.randomUUID();
      hold(frameStore, draftId, { isClone: true, project, view: new CloneStartView() });
      if (focus) {
        frameStore.navigate({ kind: "draft", draftId });
      }
    },
  };
}

/** Resolve a draft address only in its own window, never minting one on a stale link. */
export function sessionDraftAt(
  context: DestinationContext,
  draftId: string,
): SessionDraft | undefined {
  const held = context.draftStore.peekNewSession(draftId);
  const draft = held?.valueOf(DRAFT_DESTINATION, () => undefined);
  return draft?.owner.deref() === context.frameStore ? draft : undefined;
}

type DestinationContext = Pick<ScreenContext, "frameStore" | "draftStore">;

type DraftDestination =
  | { readonly isClone: false; readonly project: NewSessionProject | undefined }
  | { readonly isClone: true; readonly project: NewSessionProject; readonly view: CloneStartView };

// The app shares a draft store across windows, so a copied address must not grant access.
const DRAFT_DESTINATION = new HeldValueKey<
  (SessionDraft & { readonly owner: WeakRef<WindowStore> }) | undefined
>();
