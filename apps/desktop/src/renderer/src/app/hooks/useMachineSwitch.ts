import { useEffect, useState } from "react";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { OpenWindows } from "#renderer/services/window/open-windows.js";
import type { DraftStore } from "#renderer/store/drafts.js";
import { pendingSaves, UnsavedDraft } from "#renderer/store/persistence/flush.js";
import type { SessionStoreRegistry } from "#renderer/store/session/registry.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { DesktopSelection } from "../window/machines.js";
import type { WindowStores } from "../window/stores.js";

/** A switch discards only edits the current view could not hand back to its owner. */
export interface SwitchQuestion {
  readonly owner: WindowStore;
  readonly words: readonly string[];
  readonly answer: (discard: boolean) => void;
}

/** A device has one machine in view, even with several windows or a detached pane. */
export function useMachineSwitch(
  bridge: PlatformBridge,
  selection: DesktopSelection | undefined,
  openWindows: OpenWindows,
  windows: WindowStores,
  drafts: DraftStore,
  sessions: SessionStoreRegistry,
): SwitchQuestion | undefined {
  const [question, ask] = useState<SwitchQuestion>();
  useEffect(() => {
    let current = true;
    let pending: (() => void) | undefined;
    const active = () => current && !bridge.remote?.view.aborted;
    const guard = (commit: () => void): void => {
      if (!active() || windows.drag) return;
      const guarding = pending !== undefined;
      pending = commit;
      if (guarding) return;
      const since = pendingSaves.failures;
      let approved: (() => boolean) | undefined;
      const cancel = (): void => {
        pending = undefined;
      };
      const refused = (): void => {
        if (!active()) return;
        cancel();
        windows.commandWindow()?.store.showFailure("Couldn’t save changes · Try switching again");
      };
      const finish = (): void => {
        if (!active()) return;
        if (pendingSaves.failures !== since) return refused();
        const move = pending;
        pending = undefined;
        if (!approved?.()) return;
        if (isSending(drafts, sessions)) {
          windows
            .commandWindow()
            ?.store.showFailure(
              "Wait for the message to finish sending before switching computers.",
            );
          return;
        }
        move?.();
      };
      const saved = (frozen: ReadonlySet<WindowStore>): void => {
        if (!active()) return;
        if (windows.list().some(({ store }) => !frozen.has(store))) return refused();
        if (isSending(drafts, sessions) || !hasTemporaryInput(drafts, sessions)) {
          finish();
          return;
        }
        if (!windows.commandWindow()) openWindows.open(bridge.window.lastUsedWindowId);
        const owner = windows.commandWindow();
        if (!owner) {
          cancel();
          return;
        }
        openWindows.open(owner.openWindow.windowId);
        const answer = (discard: boolean): void => {
          if (!active()) return;
          ask(undefined);
          if (discard) finish();
          else cancel();
        };
        const words = sessions.openSessionIds.flatMap(
          (id) => sessions.peek(id)?.unsentText() ?? [],
        );
        ask({ owner: owner.store, answer, words });
      };
      void windows.approveLeaving().then((check) => {
        if (!check || !active()) {
          cancel();
          return;
        }
        approved = check;
        // A failed draft stays with its composer. Recheck the live state after the flush.
        const frozen = new Set(windows.list().map(({ store }) => store));
        void windows.flushBeforeLeaving(since).then(
          () => saved(frozen),
          (failure: unknown) => {
            if (failure instanceof UnsavedDraft && hasTemporaryInput(drafts, sessions))
              saved(frozen);
            else refused();
          },
        );
      }, cancel);
    };
    const release = selection?.bind(windows, guard) ?? bridge.web?.guardSwitch(guard);
    return () => {
      current = false;
      release?.();
      if (selection?.retired || bridge.remote?.view.aborted) drafts.dispose();
    };
  }, [bridge, selection, openWindows, windows, drafts, sessions]);
  return question;
}

/** Session drafts already held by their service survive both a switch and a reload. */
export function hasTemporaryInput(drafts: DraftStore, sessions: SessionStoreRegistry): boolean {
  return (
    drafts.hasTemporaryInput() ||
    sessions.openSessionIds.some((id) => sessions.peek(id)?.hasTemporaryInput())
  );
}

function isSending(drafts: DraftStore, sessions: SessionStoreRegistry): boolean {
  return drafts.isSending || sessions.openSessionIds.some((id) => sessions.peek(id)?.isSending);
}
