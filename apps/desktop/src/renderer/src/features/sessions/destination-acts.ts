import type { ScreenContext } from "#renderer/registries/screens/context.js";
import type { SessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { HeldValueKey, type HeldValues } from "#renderer/store/session/held-values.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { NewSessionProject } from "./new-session/control-contract.js";

/** A pick held by its originating window, including the state of the draft at that address. */
export type SessionDraft = {
  readonly draftId: string;
  readonly held: HeldValues;
} & DraftDestination;

/** Open a session or a fresh draft. No project or draft content goes into the address. */
export function sessionDestinationActs(context: DestinationContext): SessionDestinations {
  const { frameStore, draftStore } = context;
  function open(destination: DraftDestination): void {
    const draftId = crypto.randomUUID();
    frameStore.navigate(
      { kind: "draft", draftId },
      {
        afterCommit: () => {
          // A leave guard can still decline the move. Reserve space only once it commits.
          const held = draftStore.newSession(draftId);
          held.valueOf(DRAFT_DESTINATION, () => ({
            owner: new WeakRef(frameStore),
            draftId,
            held,
            ...destination,
          }));
        },
      },
    );
  }
  return {
    openSession: (sessionId) => {
      frameStore.navigate({ kind: "session", sessionId });
    },
    openDraft: (project) => {
      open({ isClone: false, project });
    },
    openClone: (project) => {
      open({ isClone: true, project });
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

/** The stores that identify a view and hold the contents of its unsent drafts. */
type DestinationContext = Pick<ScreenContext, "frameStore" | "draftStore">;

type DraftDestination =
  | { readonly isClone: false; readonly project: NewSessionProject | undefined }
  | { readonly isClone: true; readonly project: NewSessionProject };

// The app shares a draft store across windows, so a copied address must not grant access.
const DRAFT_DESTINATION = new HeldValueKey<
  (SessionDraft & { readonly owner: WeakRef<WindowStore> }) | undefined
>();
