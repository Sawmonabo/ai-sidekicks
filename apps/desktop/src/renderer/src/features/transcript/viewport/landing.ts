// A landing on one row: a link to a message, a find step or Home names the row, the window centers
// on it, and the committed render that holds it scrolls there. Until it lands, no scroll sample
// moves the reading state, so the landing wins over a return to the tail.
//
// A landing first waits for the screen it will show: the row and the rows around it, as far as
// the drawn band reaches, each drawn whole (its formulas, pictures and command output ready), and
// no row the feed still holds out of the list among them, the landing's own row included, since a
// held row joins the list where it sits. Those rows are handed to the feed as within reach while
// it waits, so their outputs are parsed. Nothing moves while it waits, and a newer landing replaces
// a waiting one. The tail's jump waits the same way.

import type { Unsubscribe } from "#shared/preload-api.js";
import { type ScrollCaller } from "#renderer/lib/scroll/callers.js";
import { MOTION_DURATIONS_MS } from "#renderer/styles/motion.js";
import { TRANSCRIPT_DRAWN_BAND_SCREEN_HEIGHTS } from "./caps.js";
import { type ReadingAnchor } from "./reading-anchor.js";
import { type ViewportRowReach } from "./row-reach.js";
import { type ViewportRow } from "./snapshot.js";
import { type TranscriptRowVirtualizer, type VirtualizerOptions } from "./virtualizer-options.js";

/** Dependencies of a `ViewportLanding`. */
export interface ViewportLandingOptions {
  readonly anchor: ReadingAnchor;
  readonly virtualizerOptions: VirtualizerOptions;
  /** The virtualizer that lays the rows out, once it is bound. */
  readonly virtualizer: () => TranscriptRowVirtualizer | undefined;
  /** A published key's index, or `undefined` when the window does not hold it. */
  readonly indexOfRowKey: (rowKey: string) => number | undefined;
  /**
   * Runs one pass of the window over the last conditions, answering whether the rows the
   * viewport holds changed; `undefined` before any conditions were handed over.
   */
  readonly runOwnPass: () => boolean | undefined;
  /** Puts keyboard focus on the log, where a link's landing hands it. */
  readonly focusLog: () => void;
  /** The log the viewport was last handed, oldest first. */
  readonly logRows: () => readonly ViewportRow[];
  /** A row's position in that log, or `undefined` for a key it lacks. */
  readonly logPositionOf: (rowKey: string) => number | undefined;
  /** The height a row is laid out at, in pixels: measured, remembered or estimated. */
  readonly rowHeightPx: (rowKey: string) => number;
  /** The box's height in pixels, `0` before the first sample. */
  readonly viewportHeightPx: () => number;
  /**
   * The offset that shows the content's end, read from the library's total size, which rebuilds
   * its layout memo; `ScrollController.maximumScrollTop`, `undefined` with no box attached.
   */
  readonly maximumScrollTop: () => number | undefined;
  /** Whether a row draws whole if mounted now; see `TranscriptRowPreparation.isReady`. */
  readonly isRowPrepared: (rowKey: string) => boolean;
  /** Whether the feed holds a row out of the list until it draws whole. */
  readonly isRowHeldOut: (rowKey: string) => boolean;
  /**
   * Whether the feed holds a row out right after the listed row `rowKey`, or before the first
   * listed row for `undefined`.
   */
  readonly holdsRowAfter: (rowKey: string | undefined) => boolean;
  /** Hear each time any row's work lands. Returns the unsubscribe. */
  readonly subscribeToRowWork: (listener: () => void) => Unsubscribe;
  /** Where a waiting landing hands over the rows it will show as within reach. */
  readonly rowReach: ViewportRowReach;
  /** A landing starts: the frame draws the rows it ends on first, the band beyond them after. */
  readonly onLanding: () => void;
}

/**
 * How reading toward a linked message the log lacks stands: still reading the page around it, or
 * answered that the daemon holds no row there.
 */
export type MessageReadBack = "reading-back" | "not-in-history";

/** A link to a message as one render names it: the row it lands on and its reading back. */
export interface MessageLink {
  readonly isRestoring?: boolean;
  /** A new explicit jump may point at the last landing again. */
  readonly visit?: object | undefined;
  /** The drawn row the link lands on, or `undefined` while the window holds none. */
  readonly landingRowKey: string | undefined;
  /** How reading back toward a message the log lacks stands, or `undefined` when none is owed. */
  readonly readBack: MessageReadBack | undefined;
}

/** Where a landing puts its row: at the top of the box, in its middle, or at its foot. */
export type LandingAlignment = "start" | "center" | "end";

/**
 * Who lands the reader on one row: a link to a message, a find step, Home, or a shift-arrow
 * moving a selection's end in a row the window let go. Only a link's landing takes focus; the
 * others keep it where the person pressed.
 */
export type RowLandingCaller = Extract<
  ScrollCaller,
  "message-anchor" | "find-match" | "jump-to-head" | "row-reveal"
>;

/** The row a landing asked for, from the ask until the render that holds it scrolls there. */
export class ViewportLanding {
  readonly #anchor: ReadingAnchor;
  readonly #virtualizerOptions: VirtualizerOptions;
  readonly #virtualizer: () => TranscriptRowVirtualizer | undefined;
  readonly #indexOfRowKey: (rowKey: string) => number | undefined;
  readonly #runOwnPass: () => boolean | undefined;
  readonly #focusLog: () => void;
  readonly #logRows: () => readonly ViewportRow[];
  readonly #logPositionOf: (rowKey: string) => number | undefined;
  readonly #rowHeightPx: (rowKey: string) => number;
  readonly #viewportHeightPx: () => number;
  readonly #maximumScrollTop: () => number | undefined;
  readonly #isRowPrepared: (rowKey: string) => boolean;
  readonly #isRowHeldOut: (rowKey: string) => boolean;
  readonly #holdsRowAfter: (rowKey: string | undefined) => boolean;
  readonly #subscribeToRowWork: (listener: () => void) => Unsubscribe;
  readonly #rowReach: ViewportRowReach;
  readonly #onLanding: () => void;
  /** The landing waiting for its screen, and the row and alignment that screen is read around. */
  #waiting:
    | {
        readonly rowKey: string;
        readonly alignment: LandingAlignment;
        readonly land: () => void;
      }
    | undefined;
  #stopHearingRowWork: Unsubscribe | undefined;
  /**
   * The row a landing asked for and who asked, until the committed render that holds it scrolls
   * there; no scroll sample moves the reading state meanwhile.
   */
  #pendingLanding: { readonly rowKey: string; readonly caller: RowLandingCaller } | undefined;
  /** The row a link's message last landed on, so naming it again does not pull the reader back. */
  #messageRowKey: string | undefined;
  #messageVisit: object | undefined;
  #restoredRowKey: string | undefined;
  /** Whether following ended for a linked message still being read back. */
  #isReadingBackToMessage = false;
  #isShown = true;
  #pendingFlash: string | undefined;
  #cancelFlash: (() => void) | undefined;
  #disposed = false;

  public constructor(options: ViewportLandingOptions) {
    this.#anchor = options.anchor;
    this.#virtualizerOptions = options.virtualizerOptions;
    this.#virtualizer = options.virtualizer;
    this.#indexOfRowKey = options.indexOfRowKey;
    this.#runOwnPass = options.runOwnPass;
    this.#focusLog = options.focusLog;
    this.#logRows = options.logRows;
    this.#logPositionOf = options.logPositionOf;
    this.#rowHeightPx = options.rowHeightPx;
    this.#viewportHeightPx = options.viewportHeightPx;
    this.#maximumScrollTop = options.maximumScrollTop;
    this.#isRowPrepared = options.isRowPrepared;
    this.#isRowHeldOut = options.isRowHeldOut;
    this.#holdsRowAfter = options.holdsRowAfter;
    this.#subscribeToRowWork = options.subscribeToRowWork;
    this.#rowReach = options.rowReach;
    this.#onLanding = options.onLanding;
  }

  /** A saved offset can be applied only once row preparation and the landing have both settled. */
  public get hasSettled(): boolean {
    return this.#waiting === undefined && !this.isPending;
  }

  /** Whether a landing waits for the render that holds its row. */
  public get isPending(): boolean {
    return this.#pendingLanding !== undefined;
  }

  /**
   * The offset the pending landing scrolls to, over the rows as the library now lays them out:
   * its row at the top of the box, or in its middle for a find match, within the scroll range;
   * `undefined` with none pending or while the window does not hold its row.
   */
  public pendingTargetPx(): number | undefined {
    const landing = this.#pendingLanding;
    const virtualizer = this.#virtualizer();
    const index = landing === undefined ? undefined : this.#indexOfRowKey(landing.rowKey);
    if (landing === undefined || virtualizer === undefined || index === undefined) {
      return undefined;
    }
    // Reads the library's total size, which rebuilds its layout memo when a row measured since,
    // so the cache read is current.
    const maximumScrollTop = this.#maximumScrollTop();
    const item = virtualizer.measurementsCache[index];
    if (maximumScrollTop === undefined || item === undefined) {
      return undefined;
    }
    const viewportHeightPx = this.#viewportHeightPx();
    const startPx =
      alignmentOf(landing.caller) === "center"
        ? item.start + (item.size - viewportHeightPx) / 2
        : item.start;
    return Math.max(0, Math.min(startPx, maximumScrollTop));
  }

  /**
   * Lands the reader on one row, as a link to a message, a find step or Home does, once the screen
   * it will show draws whole; see `#landOnRowNow`.
   */
  public landOnRow(rowKey: string, caller: RowLandingCaller): void {
    this.landOncePrepared(rowKey, alignmentOf(caller), (hasWaited) => {
      this.#landOnRowNow(rowKey, caller, hasWaited);
    });
  }

  /**
   * Follows a link to a message: lands on its row once per row, since the key goes `undefined`
   * while the row is folded away or let go and its return must not pull the reader back or take
   * the focus. The link is the reader's own ask, so following ends while its message is read back,
   * and the tail neither pulls the view nor lets go of the stretches arriving above; read to both
   * ends of history or a failed read without it, the view stays where the reader is.
   */
  public followMessageLink(link: MessageLink): void {
    const { landingRowKey, readBack } = link;
    if (
      landingRowKey !== undefined &&
      (landingRowKey !== this.#messageRowKey || link.visit !== this.#messageVisit)
    ) {
      this.#messageVisit = link.visit;
      this.#messageRowKey = landingRowKey;
      this.#restoredRowKey = link.isRestoring ? landingRowKey : undefined;
      this.landOnRow(landingRowKey, "message-anchor");
    }
    if (readBack !== "reading-back") {
      this.#isReadingBackToMessage = false;
    } else if (!this.#isReadingBackToMessage) {
      this.#isReadingBackToMessage = true;
      this.#anchor.stopFollowing();
    }
  }

  /**
   * Runs `land` once the rows the box would show with `rowKey` at `alignment` draw whole: at once
   * when they do, else when the last of their work lands or the last held row among them joins
   * the list (`retryWaiting`). `hasWaited` tells `land` it runs outside the caller's act. Replaces
   * any landing still waiting.
   */
  public landOncePrepared(
    rowKey: string,
    alignment: LandingAlignment,
    land: (hasWaited: boolean) => void,
  ): void {
    this.#stopWaiting();
    if (this.#isScreenPrepared(rowKey, alignment)) {
      this.#rowReach.reachLanding(NO_ROW_KEYS);
      land(false);
      return;
    }
    this.#waiting = {
      rowKey,
      alignment,
      land: () => {
        land(true);
      },
    };
    this.#stopHearingRowWork = this.#subscribeToRowWork(() => {
      this.retryWaiting();
    });
  }

  /**
   * Lands a waiting landing whose screen now draws whole: called when any row's work lands and
   * once the viewport is handed a new log, which a held row joining brings.
   */
  public retryWaiting(): void {
    const waiting = this.#waiting;
    if (waiting !== undefined && this.#isScreenPrepared(waiting.rowKey, waiting.alignment)) {
      this.#stopWaiting();
      waiting.land();
    }
  }

  /**
   * Scrolls to the row `landOnRow` named once the window holds it, through the library's own
   * index scroll, which re-aims as the estimated rows around it measure: a link's row and Home's
   * at the top of the viewport, a find match in its middle. Called from the same layout effect as
   * the position hold, when the virtualizer counts the rows the window holds. A link's landing
   * hands the log focus, so the keyboard reads on from the message.
   */
  public commitPendingLanding(): void {
    const landing = this.#pendingLanding;
    const virtualizer = this.#virtualizer();
    if (this.#disposed || !virtualizer) return;
    if (!landing) {
      this.#flashVisibleRow();
      return;
    }
    const index = this.#indexOfRowKey(landing.rowKey);
    if (index === undefined) {
      return;
    }
    this.#pendingLanding = undefined;
    this.clearFlash();
    this.#virtualizerOptions.scrollFor(landing.caller, () => {
      virtualizer.scrollToIndex(index, { align: alignmentOf(landing.caller) });
    });
    const link = landing.caller === "message-anchor" && landing.rowKey !== this.#restoredRowKey;
    if (link) this.#focusLog();
    if (link || landing.caller === "find-match") {
      this.#pendingFlash = landing.rowKey;
      this.#flashVisibleRow();
    }
  }

  /** A hidden landing owes its mark until the log becomes visible. */
  public noteShown(shown: boolean): void {
    this.#isShown = shown;
    if (shown) this.#flashVisibleRow();
    else this.#cancelFlash?.();
  }

  /** The reader moved on, or the container went away. */
  public clearFlash(): void {
    this.#pendingFlash = undefined;
    this.#cancelFlash?.();
  }

  /** Terminal: no landing commits or waits after it. */
  public dispose(): void {
    this.clearFlash();
    this.#disposed = true;
    this.#stopWaiting();
  }

  /**
   * Lands the reader on one row: reading starts at it, the window centers on it however far from
   * the window it sits, and `commitPendingLanding` brings it into view. A link's row may not be in
   * the log yet; the pass that brings it centers the window then. Until it lands, the landing wins
   * over a return to the tail.
   */
  #landOnRowNow(rowKey: string, caller: RowLandingCaller, hasWaited: boolean): void {
    this.#anchor.readFrom(rowKey);
    this.#pendingLanding = { rowKey, caller };
    this.#onLanding();
    const hasRowSetChanged = this.#runOwnPass();
    if (hasRowSetChanged === undefined) {
      return;
    }
    // A row the window already held lands now: the virtualizer still counts the same rows. A row
    // the pass brought in lands once the render that holds it commits.
    // A link's landing is asked from a render, whose commit lands it; a landing that waited was
    // asked from no render, so none follows.
    if (!hasRowSetChanged && (caller !== "message-anchor" || hasWaited)) {
      this.commitPendingLanding();
    }
  }

  /**
   * Whether every row the box would show with `rowKey` at `alignment` draws whole, the band the
   * virtualizer draws beyond the box included, walked over the log at the heights the rows are
   * laid out at, with no held row beside any of them. The walked rows are handed over as within
   * reach first, so the answer counts the parses that finish at once.
   */
  #isScreenPrepared(rowKey: string, alignment: LandingAlignment): boolean {
    const position = this.#logPositionOf(rowKey);
    if (position === undefined) {
      this.#rowReach.reachLanding([rowKey]);
      return !this.#isRowHeldOut(rowKey) && this.#isRowPrepared(rowKey);
    }
    const rows = this.#logRows();
    const viewportHeightPx = this.#viewportHeightPx();
    const bandPx = viewportHeightPx * TRANSCRIPT_DRAWN_BAND_SCREEN_HEIGHTS;
    const halfPx = viewportHeightPx / 2 + bandPx;
    const [abovePx, belowPx] =
      alignment === "start"
        ? [bandPx, viewportHeightPx + bandPx]
        : alignment === "center"
          ? [halfPx, halfPx]
          : [viewportHeightPx + bandPx, 0];
    // The row at the foot of the box fills it from below; any other row fills it from its top.
    const screenRowKeys = [rowKey];
    let walkedPx = alignment === "end" ? this.#rowHeightPx(rowKey) : 0;
    let index = position - 1;
    for (; index >= 0 && walkedPx < abovePx; index -= 1) {
      const row = rows[index];
      if (row === undefined) {
        break;
      }
      screenRowKeys.push(row.key);
      walkedPx += this.#rowHeightPx(row.key);
    }
    const rowKeyAboveScreen = rows[index]?.key;
    walkedPx = this.#rowHeightPx(rowKey);
    for (index = position + 1; index < rows.length && walkedPx < belowPx; index += 1) {
      const row = rows[index];
      if (row === undefined) {
        break;
      }
      screenRowKeys.push(row.key);
      walkedPx += this.#rowHeightPx(row.key);
    }
    this.#rowReach.reachLanding(screenRowKeys);
    // A held row joins right after the listed row it follows, so each walked row is asked whether
    // one follows it, and the row above the walk too.
    return (
      !this.#isRowHeldOut(rowKey) &&
      !this.#holdsRowAfter(rowKeyAboveScreen) &&
      screenRowKeys.every(
        (screenRowKey) => this.#isRowPrepared(screenRowKey) && !this.#holdsRowAfter(screenRowKey),
      )
    );
  }

  // A jump can commit before its virtual row mounts. Its next commit supplies
  // the measured element. Size the tint to the visible slice, even on a huge reply.
  #flashVisibleRow(): void {
    const key = this.#pendingFlash;
    if (!this.#isShown || !key) return;
    const virtualizer = this.#virtualizer();
    if (!virtualizer) return;
    const index = this.#indexOfRowKey(key);
    if (index === undefined) {
      this.#pendingFlash = undefined;
      return;
    }
    const item = virtualizer.measurementsCache[index];
    const offset = virtualizer.scrollOffset;
    if (!item || offset === null) return;
    const element = virtualizer.elementsCache.get(item.key);
    if (!element) return;
    const top = Math.max(0, offset - item.start);
    const bottom = Math.max(0, item.end - offset - this.#viewportHeightPx());
    if (top + bottom >= item.size) return;
    this.#pendingFlash = undefined;
    // This landing mark fades even under reduced motion. No row moves.
    if (typeof element.animate !== "function") return;
    element.style.setProperty("--meridian-landing-inset", `${String(top)}px ${String(bottom)}px`);
    const flash = element.animate([{ opacity: 1 }, { opacity: 0 }], {
      pseudoElement: "::after",
      duration: MOTION_DURATIONS_MS["motion-flash"],
      easing: "ease-out",
    });
    const cancel = (): void => {
      flash.cancel();
      release();
    };
    const release = (): void => {
      if (this.#cancelFlash === cancel) {
        this.#cancelFlash = undefined;
        element.style.removeProperty("--meridian-landing-inset");
      }
    };
    this.#cancelFlash = cancel;
    void flash.finished.then(release, release);
  }

  #stopWaiting(): void {
    this.#waiting = undefined;
    this.#rowReach.reachLanding(NO_ROW_KEYS);
    this.#stopHearingRowWork?.();
    this.#stopHearingRowWork = undefined;
  }
}

/** Where a landing puts its row: a find match in the middle of the box, any other at its top. */
function alignmentOf(caller: RowLandingCaller): Exclude<LandingAlignment, "end"> {
  return caller === "find-match" ? "center" : "start";
}

/** What a landing hands over once it stops waiting. */
const NO_ROW_KEYS: readonly string[] = Object.freeze([]);
