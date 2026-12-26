// The pane block's live arrangement: which panes are open, their order along the row, the side of
// the conversation the block stands on, and where the terminal sits. The sizes a person set are
// kept for the install, not the view (`kept-sizes.ts`).
//
// One pane per kind: a second open of a kind focuses the pane already open and re-points it at
// the address's entity. The pane registry (`registries/panes/registry.ts`) enforces one pane per
// entity again structurally, so neither side trusts the other. The terminal is kept last in
// `panes`, so a row position is the same index in both.
//
// State lives in the class rather than React: every mutation publishes one new immutable
// `PaneLayoutState` that React reads through `useSyncExternalStore`, so `useState` never
// becomes a second source of truth.

import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { clampedRowIndex } from "#renderer/hooks/useWindowedRovingIndex.js";
import type { BlockPaneAddress, PaneLink } from "#renderer/routing/panes/address.js";
import { paneEntitiesAreEqual } from "#renderer/routing/panes/entity-record.js";
import {
  DEFAULT_PANE_BLOCK_SIDE,
  DEFAULT_TERMINAL_PLACE,
  highestOrdinal,
  rowPanes,
  terminalPane,
  type OpenedPane,
  type PaneLayoutState,
  type SessionPane,
  type TerminalPlace,
} from "./state.js";
import {
  decodePaneLayoutSnapshot,
  encodePaneLayoutSnapshot,
  restoredPlacement,
  type DecodedPaneLayoutSnapshot,
  type PaneLayoutSnapshotRecord,
} from "./snapshot.js";

/** The live pane block of one session view; every mutation publishes one new state. */
export class PaneLayoutStore {
  readonly #changes = new Emitter<PaneLayoutState>("pane layout change");
  #state: PaneLayoutState = {
    panes: [],
    focusedPaneId: undefined,
    side: DEFAULT_PANE_BLOCK_SIDE,
    terminalPlace: DEFAULT_TERMINAL_PLACE,
    fullWidthPaneId: undefined,
    lastOpened: undefined,
    revision: 0,
  };
  #nextPaneOrdinal = 1;
  #openSerial = 0;
  // A pane whose subject is still unknown belongs in the saved record only.
  readonly #pending = new Map<SessionPane, number>();
  #savedFocus: string | undefined;
  readonly #raise: ((address: BlockPaneAddress | undefined) => boolean) | undefined;

  public constructor(raise?: (address: BlockPaneAddress | undefined) => boolean) {
    this.#raise = raise;
  }

  /** The current state. Always the state the last notification carried. */
  public snapshot(): PaneLayoutState {
    return this.#state;
  }

  /** Subscribes to transitions; the `useSyncExternalStore` half. */
  public subscribe(listener: (state: PaneLayoutState) => void): Unsubscribe {
    return this.#changes.subscribe(listener);
  }

  /**
   * Opens a pane, or focuses the one of that kind already open and re-points it at the address's
   * entity, and returns its id. A main pane lands beside the pane it was opened from, else beside
   * the focused pane, else at the row's end; the terminal takes its place against the row. Either
   * way the pane is brought into view, and a pane holding the full width gives it up first.
   */
  public open(
    address: BlockPaneAddress | { readonly kind: "inspector"; readonly refusal: Refusal },
    link?: PaneLink,
    isPassive = false,
  ): string {
    this.#pending.clear();
    this.#savedFocus = undefined;
    if (this.#raise?.("refusal" in address ? undefined : address)) {
      // Raising a detached pane also supersedes a restore in progress.
      this.#commit({});
      return address.kind;
    }
    const openRefusal = "refusal" in address ? address.refusal : undefined;
    const entity = "entity" in address ? address.entity : undefined;
    const { panes, focusedPaneId } = this.#state;
    const existing = panes.find((pane) => pane.kind === address.kind);
    if (existing !== undefined) {
      const returnFocusPaneId =
        address.kind === "inspector" && focusedPaneId && focusedPaneId !== existing.paneId
          ? focusedPaneId
          : existing.returnFocusPaneId;
      this.#commit({
        panes:
          (existing.isPassive === true) === isPassive &&
          paneEntitiesAreEqual(existing.entity, entity) &&
          existing.openRefusal === openRefusal &&
          existing.returnFocusPaneId === returnFocusPaneId &&
          existing.restoreFocus === link?.restoreFocus
            ? panes
            : panes.map((pane) =>
                pane.paneId === existing.paneId
                  ? {
                      ...pane,
                      isPassive,
                      restoredReview: undefined,
                      entity,
                      openRefusal,
                      returnFocusPaneId,
                      restoreFocus: link?.restoreFocus,
                    }
                  : pane,
              ),
        focusedPaneId: existing.paneId,
        fullWidthPaneId: undefined,
        lastOpened: this.#nextOpened(existing.paneId),
      });
      return existing.paneId;
    }

    const paneId = this.#mintPaneId();
    const sourcePaneId = link?.linkedSourcePaneId;
    const pane: SessionPane = {
      paneId,
      kind: address.kind,
      ...(isPassive ? { isPassive } : {}),
      entity,
      ...(openRefusal ? { openRefusal } : {}),
      returnFocusPaneId: focusedPaneId,
      restoreFocus: link?.restoreFocus,
    };
    const row = [...rowPanes(panes)];
    const terminal = terminalPane(panes);
    if (pane.kind === "terminal") {
      row.push(pane);
    } else {
      const besideSource = row.findIndex((candidate) => candidate.paneId === sourcePaneId);
      const besideFocus = row.findIndex((candidate) => candidate.paneId === focusedPaneId);
      const anchor = pane.kind === "browser" ? -1 : besideSource >= 0 ? besideSource : besideFocus;
      row.splice(anchor >= 0 ? anchor + 1 : row.length, 0, pane);
      if (terminal !== undefined) {
        row.push(terminal);
      }
    }
    this.#commit({
      panes: row,
      focusedPaneId: paneId,
      fullWidthPaneId: undefined,
      lastOpened: this.#nextOpened(paneId),
    });
    return paneId;
  }

  /**
   * Closes one pane, leaving every other where it stands. Focus goes back to the pane that was
   * focused when the closed one opened, while it is still open; a pane holding the full width
   * gives it up first.
   */
  public close(paneId: string): void {
    const { panes, focusedPaneId } = this.#state;
    const closing = panes.find((pane) => pane.paneId === paneId);
    if (closing === undefined) {
      return;
    }
    this.#savedFocus = undefined;
    let position = panes.indexOf(closing);
    for (const [pending, at] of this.#pending) {
      if (at <= position) position++;
      else this.#pending.set(pending, at - 1);
    }
    const survivors = panes.filter((pane) => pane !== closing);
    const isOpen = (candidate: string | undefined): candidate is string =>
      survivors.some((pane) => pane.paneId === candidate);
    let nextFocus = survivors[survivors.length - 1]?.paneId;
    if (focusedPaneId === paneId && isOpen(closing.returnFocusPaneId)) {
      nextFocus = closing.returnFocusPaneId;
    } else if (isOpen(focusedPaneId)) {
      nextFocus = focusedPaneId;
    }
    this.#commit({ panes: survivors, focusedPaneId: nextFocus, fullWidthPaneId: undefined });
  }

  /** Focuses a pane. A pane id the layout does not hold changes nothing. */
  public focus(paneId: string): void {
    if (
      (this.#state.focusedPaneId === paneId && !this.#savedFocus) ||
      !this.#state.panes.some((pane) => pane.paneId === paneId)
    ) {
      return;
    }
    this.#savedFocus = undefined;
    this.#commit({ focusedPaneId: paneId });
  }

  /**
   * Moves a main pane one place along the row, the keyboard's move. Past the row's end that faces
   * the conversation the whole block moves to the conversation's other side, its order kept; past
   * the end at the window's edge nothing moves.
   */
  public movePane(paneId: string, step: 1 | -1): void {
    const { panes, side } = this.#state;
    const row = rowPanes(panes);
    const from = row.findIndex((pane) => pane.paneId === paneId);
    if (from < 0) {
      return;
    }
    const to = from + step;
    if (to >= 0 && to < row.length) {
      this.#commit({ panes: withRowOrder(panes, from, to) });
      return;
    }
    // The conversation sits left of a block on the right, so the row's first pane faces it.
    const isPastConversation = side === "right" ? to < 0 : to >= row.length;
    if (isPastConversation) {
      this.#commit({ side: side === "right" ? "left" : "right" });
    }
  }

  /** Drops a main pane at a place in the row, the pointer's move; clamped, never refused. */
  public reorderPane(paneId: string, toRowPosition: number): void {
    const { panes } = this.#state;
    const row = rowPanes(panes);
    const from = row.findIndex((pane) => pane.paneId === paneId);
    if (from < 0) {
      return;
    }
    const to = clampedRowIndex(toRowPosition, row.length);
    if (to !== from) {
      this.#commit({ panes: withRowOrder(panes, from, to) });
    }
  }

  /**
   * Moves the whole block to the conversation's other side, a main pane dragged past it landing
   * at the row's end on the far side of the conversation from where it was.
   */
  public moveBlockAcross(paneId: string): void {
    const { panes, side } = this.#state;
    const row = rowPanes(panes);
    const from = row.findIndex((pane) => pane.paneId === paneId);
    if (from < 0) {
      return;
    }
    const nextSide = side === "right" ? "left" : "right";
    this.#commit({
      panes: withRowOrder(panes, from, nextSide === "left" ? 0 : row.length - 1),
      side: nextSide,
    });
  }

  /** Puts the terminal above or below the row; nothing moves with no row beside it. */
  public placeTerminal(place: TerminalPlace): void {
    const { panes, terminalPlace } = this.#state;
    if (
      place === terminalPlace ||
      terminalPane(panes) === undefined ||
      rowPanes(panes).length === 0
    ) {
      return;
    }
    this.#commit({ terminalPlace: place });
  }

  /** Gives one open pane the whole width, or gives the width back with `undefined`. */
  public setFullWidth(paneId: string | undefined): void {
    if (
      this.#state.fullWidthPaneId === paneId ||
      (paneId !== undefined && !this.#state.panes.some((pane) => pane.paneId === paneId))
    ) {
      return;
    }
    this.#commit({ fullWidthPaneId: paneId });
  }

  /** Pending panes retain their places across writes, even if another pane moves or closes. */
  public toSnapshot(): PaneLayoutSnapshotRecord {
    const panes = [...this.#state.panes];
    for (const [pane, index] of this.#pending) panes.splice(index, 0, pane);
    return encodePaneLayoutSnapshot({
      ...this.#state,
      panes: terminalLast(panes),
      focusedPaneId: this.#savedFocus ?? this.#state.focusedPaneId,
    });
  }

  public get pendingPanes(): readonly SessionPane[] {
    return [...this.#pending.keys()];
  }

  /** Restore the block's placement before letting any of its subjects onto the screen. */
  public restore(
    snapshot: unknown,
    placement: { side: boolean; terminalPlace: boolean },
  ): DecodedPaneLayoutSnapshot {
    const decoded = decodePaneLayoutSnapshot(snapshot);
    if (this.#state.revision === 0) {
      this.#nextPaneOrdinal = highestOrdinal(decoded.panes) + 1;
      this.#savedFocus = decoded.focusedPaneId;
      terminalLast(decoded.panes).forEach((pane, index) => this.#pending.set(pane, index));
    }
    this.#commit(restoredPlacement(this.#state, decoded, placement));
    return decoded;
  }

  /** A later open retires the pending identities, including when that pane closed again. */
  public confirmSubject(
    pane: SessionPane,
    present: boolean,
    restoredReview?: SessionPane["restoredReview"],
  ): void {
    const index = this.#pending.get(pane);
    if (!present || index === undefined) restoredReview?.releaseGit?.();
    if (index === undefined) return;
    this.#pending.delete(pane);
    const panes = [...this.#state.panes];
    let position = index;
    for (const [other, at] of this.#pending) {
      if (at < index) position--;
      else if (!present) this.#pending.set(other, at - 1);
    }
    if (present) panes.splice(position, 0, restoredReview ? { ...pane, restoredReview } : pane);
    const selected = this.#savedFocus === pane.paneId;
    if (selected || !this.#pending.size) this.#savedFocus = undefined;
    this.#commit({
      panes: terminalLast(panes),
      focusedPaneId:
        selected && present ? pane.paneId : (this.#state.focusedPaneId ?? panes[0]?.paneId),
    });
  }

  /** The next pane id this layout has not used. */
  #mintPaneId(): string {
    const paneId = `pane-${String(this.#nextPaneOrdinal)}`;
    this.#nextPaneOrdinal += 1;
    return paneId;
  }

  #nextOpened(paneId: string): OpenedPane {
    this.#openSerial += 1;
    return { paneId, serial: this.#openSerial };
  }

  #commit(change: Partial<PaneLayoutState>): void {
    if (change.panes) {
      for (const { restoredReview } of this.#state.panes) {
        if (restoredReview && !change.panes.some((pane) => pane.restoredReview === restoredReview))
          restoredReview.releaseGit?.();
      }
    }
    this.#state = { ...this.#state, ...change, revision: this.#state.revision + 1 };
    this.#changes.emit(this.#state);
  }
}

/** The panes with the row's pane at `from` moved to `to`, the terminal staying last. */
function withRowOrder(
  panes: readonly SessionPane[],
  from: number,
  to: number,
): readonly SessionPane[] {
  const row = [...rowPanes(panes)];
  const [moved] = row.splice(from, 1);
  if (moved === undefined) {
    return panes;
  }
  row.splice(to, 0, moved);
  const terminal = terminalPane(panes);
  return terminal === undefined ? row : [...row, terminal];
}

/** The panes with the terminal listed last, the row's order kept. */
function terminalLast(panes: readonly SessionPane[]): readonly SessionPane[] {
  const terminal = terminalPane(panes);
  return terminal === undefined ? panes : [...rowPanes(panes), terminal];
}
