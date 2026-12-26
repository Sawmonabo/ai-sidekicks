// Restores the pane layout's saved arrangement once per session, then keeps it saved.
//
// The record is read before anything is written: a save that ran first would file an empty layout
// over the record still to be read, and a second restore would replace what the person arranged.
// The session screen mounts once per session with a layout of its own, so one restore is held for
// the mount. A failed read is not a first run: an empty block is filed only for `absent`.

import { useEffect, useState } from "react";

import type { Clock } from "#renderer/lib/clock.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import { type UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { parsePaneAddress } from "#renderer/routing/panes/parse-address.js";
import { watchPaneSubject } from "#renderer/services/daemon/session/pane-subject.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import {
  decodePaneLayoutSnapshot,
  encodePaneLayoutSnapshot,
  restoredPlacement,
} from "../snapshot.js";
import { type PaneLayoutStore } from "../store.js";
import {
  CoalescingLayoutWriter,
  WRITER_RETIREMENT,
  type PersistedLayoutRecord,
} from "../coalescing-writer.js";
import { PANE_LAYOUT_RECORD_KEY, RestoreProgress, refusePaneLayoutSave } from "../persistence.js";

/** What the persistence hook binds: the layout, its store, the session, the refusal sinks. */
export interface PaneLayoutPersistenceOptions {
  readonly layout: PaneLayoutStore;
  readonly bridge: PlatformBridge;
  readonly clock: Clock;
  readonly uiStateStore: UiStateStore;
  readonly sessionId: string | undefined;
  /** A save failed: the refusal, and the session whose arrangement it carried. */
  readonly onSaveRefused: (refusal: Refusal, sessionId: string) => void;
  /** A restore left part of a saved arrangement closed: one refusal, and its session. */
  readonly onRestoreRefused: (refusal: Refusal, sessionId: string) => void;
  /** The saved arrangement has landed for this session, so a pane may now be opened over it. */
  readonly onRestored?: (sessionId: string) => void;
}

/**
 * Restores the pane layout once, then keeps it saved. What a restore refused goes to
 * `onRestoreRefused`; nothing is drawn for it.
 *
 * The restore must complete before the first save, or an empty layout would overwrite the
 * record it was about to read.
 */
export function usePaneLayoutPersistence(options: PaneLayoutPersistenceOptions): void {
  const { bridge, clock, layout, uiStateStore, sessionId, onSaveRefused } = options;
  const paneWindows = useLatestRef(useSessionViews().paneWindows);
  // Read when a restore lands, so a caller's fresh function does not re-run the restore effect,
  // whose cleanup would abandon a read in flight.
  const restoreRefusedRef = useLatestRef(options.onRestoreRefused);
  const restoredRef = useLatestRef(options.onRestored);

  // The session (partition) rides each write request: the writer coalesces, so a queued
  // arrangement settles after the navigation that could change the current session.
  //
  // The writer is held per store: a reconnect replaces the store without remounting this
  // screen, so the holder retires the old writer, flushing what it queued, and builds a new one.
  const { value: writer } = useSubjectScopedResource<CoalescingLayoutWriter<PersistedLayoutRecord>>(
    uiStateStore,
    undefined,
    () =>
      new CoalescingLayoutWriter<PersistedLayoutRecord>({
        write: async (partition, snapshot) => {
          const result = await uiStateStore.write(
            partition,
            PANE_LAYOUT_RECORD_KEY,
            "layout",
            snapshot,
          );
          if (result.outcome === "refused") {
            onSaveRefused(result.refusal, partition);
          }
          return result.outcome === "written";
        },
        // A rejected write is surfaced as a refusal; a layout the person can redraw must
        // not become an unhandled rejection.
        onFailed: (_error, partition) => {
          onSaveRefused(
            refusePaneLayoutSave(
              "layout-save-failed",
              "This window's pane arrangement could not be saved. It is still " +
                "on screen, and it will be saved again on the next change.",
            ),
            partition,
          );
        },
      }),
    // `flushAndClose` is one-way; this lets the holder tell a retired writer from a live one
    // after React's double mount, instead of reusing a writer that drops requests.
    WRITER_RETIREMENT,
  );

  // Closed until the read has landed, and held for the mount, so a `UiStateStore` replacement
  // leaves it as it was. It gates writes and dispatch only, so it stays out of the layout's
  // rendered state, which views announce from.
  const [restore] = useState(() => new RestoreProgress());

  useEffect(() => {
    if (sessionId === undefined) return;
    const release: (() => void)[] = [];
    const stopWatching = (): void => {
      for (const stop of release.splice(0)) stop();
    };
    const watchSubjects = (): void => {
      for (const pane of layout.pendingPanes) {
        const detached = (): boolean =>
          Boolean(
            paneWindows.current?.detachedAddress(pane.kind) ||
            paneWindows.current?.isRestoring(pane.kind),
          );
        const address = parsePaneAddress(pane.kind, pane.entity);
        if ("code" in address || address.kind === "transcript" || detached()) {
          layout.confirmSubject(pane, false);
          continue;
        }
        release.push(
          watchPaneSubject(bridge, uiStateStore, clock, sessionId, address, (present, review) =>
            layout.confirmSubject(pane, present && !detached(), review),
          ),
        );
      }
    };
    let reading: Promise<PersistedLayoutRecord | undefined> | undefined;
    const unsubscribe = layout.subscribe(() => {
      if (!layout.pendingPanes.length) stopWatching();
      if (restore.hasSettled || reading) writer.request(sessionId, layout.toSnapshot(), reading);
    });
    let superseded = false;
    let previous = layout.snapshot();
    const placed = { side: false, terminalPlace: false };
    const watchPlacement = layout.subscribe((state) => {
      placed.side ||= state.side !== previous.side;
      placed.terminalPlace ||= state.terminalPlace !== previous.terminalPlace;
      previous = state;
    });
    const read = async (): Promise<PersistedLayoutRecord | undefined> => {
      await pendingSaves.beforeLayoutRead(sessionId);
      if (superseded && !previous.revision) return;
      const outcome = await uiStateStore.readOutcome(sessionId, PANE_LAYOUT_RECORD_KEY);
      if (superseded) {
        // The last immutable state belongs to the departing view. Complete its queued
        // save with the same placement choices, without publishing to the next view.
        if (!previous.revision || outcome.outcome !== "present") return;
        const saved = decodePaneLayoutSnapshot(outcome.record.value);
        return encodePaneLayoutSnapshot({
          ...previous,
          ...restoredPlacement(previous, saved, placed),
        });
      }
      reading = undefined;
      watchPlacement();
      const acted = layout.snapshot().revision !== 0;
      const decoded =
        outcome.outcome === "present" ? layout.restore(outcome.record.value, placed) : undefined;
      for (const refusal of decoded?.refusals ?? []) restoreRefusedRef.current(refusal, sessionId);

      // Pending identities are kept in the record but not rendered. A held request can open
      // immediately over the subjects already confirmed, and retires every unanswered one.
      watchSubjects();
      restore.settle();
      const kept = layout.pendingPanes.length + layout.snapshot().panes.length;
      if (
        acted ||
        outcome.outcome === "absent" ||
        (decoded && (kept !== decoded.panes.length || !kept || decoded.refusals.length))
      ) {
        writer.request(sessionId, layout.toSnapshot());
      }
      restoredRef.current?.(sessionId);
    };
    if (restore.isUnstarted) {
      restore.start();
      reading = read();
      if (layout.snapshot().revision !== 0) writer.request(sessionId, layout.toSnapshot(), reading);
    } else {
      watchPlacement();
      watchSubjects();
    }
    return () => {
      superseded = true;
      unsubscribe();
      watchPlacement();
      stopWatching();
      for (const pane of layout.snapshot().panes) pane.restoredReview?.releaseGit?.();
      restore.abandon();
    };
  }, [
    bridge,
    clock,
    layout,
    paneWindows,
    restore,
    restoreRefusedRef,
    restoredRef,
    sessionId,
    uiStateStore,
    writer,
  ]);
}
