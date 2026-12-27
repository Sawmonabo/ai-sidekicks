// What the reader's keys, wheel, touch and presses on the log ask of the transcript frame. It hears
// them on the scroll container and its document and tells the frame what the reader did; every
// decision about the window, the position and the selection stays with the frame.

import { SelectionDrag, type SelectionDragOptions } from "./selection/drag.js";
import { innerBoxTakesScroll } from "#renderer/lib/clipping-ancestors.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { isChordPress, type KeyChord } from "#renderer/lib/chord/convention/selection-keys.js";
import { type WindowSide } from "#renderer/lib/scroll/window-side.js";
import { isAltGraphPress } from "#shared/chord.js";
import { matchesApplicationKey } from "#renderer/registries/keybindings/chord.js";

/** What the reader's input asks of the frame, each call made as the input is heard. */
export interface ViewportReaderInputOptions extends SelectionDragOptions {
  /** A press in the box began or ended; a selection dragged past an edge scrolls it meanwhile. */
  readonly notePointerDown: (isDown: boolean) => void;
  /** The box's scroll sequence ended: its `scrollend`, which a fling's momentum holds back. */
  readonly noteScrollEnd: () => void;
  /** The reader's touch landed on the log at `inputAtMs`, after it was noted as their input. */
  readonly noteTouchStart: (inputAtMs: number) => void;
  /** Select All pressed on the log: the whole conversation, not only the rows drawn. */
  readonly selectWholeConversation: () => void;
  /** The platform's press for a view's start, Home among them, on the log: its first row. */
  readonly jumpToHead: () => void;
  /** The platform's press for a view's end, End among them, on the log: its last row, following. */
  readonly jumpToTail: () => void;
}

/** Hears the reader's input on one scroll container at a time and reports it to the frame. */
export class ViewportReaderInput {
  readonly #options: ViewportReaderInputOptions;
  /** The press that can carry a text selection along an edge of this box. */
  public readonly drag: SelectionDrag;
  #pointerId: number | undefined;
  #scrollContainer: HTMLElement | undefined;
  /** Last touch position, so reversing direction inside an inner box stays in that box. */
  #lastTouchYPx: number | undefined;
  #touchStartsInsideBox = false;

  /**
   * The platform's presses for Select All and for a view's start and end pressed on the log
   * itself, and the arrow and page keys pressed at either of its ends. A key pressed in a control
   * inside a row, or already handled, is not the log's, and neither is any other key pressed with
   * a modifier; the browser's own jump is prevented because it lands on an estimated end, and its
   * own Select All because it selects only the rows drawn.
   */
  readonly #onScrollContainerKeyDown = (event: KeyboardEvent): void => {
    if (
      event.defaultPrevented ||
      event.isComposing ||
      isAltGraphPress(event, HOST_KEYBOARD_CONVENTION)
    ) {
      return;
    }
    // Any key the log hears may scroll it, from the box or from a row the focus sits in. With
    // Shift held an arrow, page or Home key extends a selection, which says no side to read.
    this.#options.noteReaderInput(
      event.timeStamp,
      event.shiftKey ? undefined : keySideOf(event.key),
    );
    if (event.target !== event.currentTarget) {
      return;
    }
    if (matchesApplicationKey(event, "a")) {
      event.preventDefault();
      this.#options.selectWholeConversation();
    } else if (isAnyChordPress(event, HOST_KEYBOARD_CONVENTION.selectionKeys.jumps.start)) {
      event.preventDefault();
      this.#options.jumpToHead();
    } else if (isAnyChordPress(event, HOST_KEYBOARD_CONVENTION.selectionKeys.jumps.end)) {
      event.preventDefault();
      this.#options.jumpToTail();
    } else if (hasModifier(event)) {
      return;
    } else if (event.key === "ArrowUp" || event.key === "PageUp") {
      this.#options.reviewPullAt("head");
    } else if (event.key === "ArrowDown" || event.key === "PageDown") {
      this.#options.reviewPullAt("tail");
    }
  };

  /** A wheel turned past an end of the log the box already stands at. */
  readonly #onScrollContainerWheel = (event: WheelEvent): void => {
    if (event.defaultPrevented || event.ctrlKey || event.deltaY === 0 || !this.#scrollContainer)
      return;
    const side = event.deltaY < 0 ? "head" : "tail";
    if (innerBoxTakesScroll(event.target, this.#scrollContainer, side)) return;
    this.#options.noteReaderInput(event.timeStamp, side);
    this.#options.reviewPullAt(side);
  };

  readonly #onScrollContainerTouchStart = (event: TouchEvent): void => {
    this.#lastTouchYPx = event.touches[0]?.clientY;
    this.#touchStartsInsideBox =
      this.#scrollContainer !== undefined &&
      innerBoxTakesScroll(event.target, this.#scrollContainer);
    if (this.#touchStartsInsideBox) return;
    this.#options.noteReaderInput(event.timeStamp);
    this.#options.noteTouchStart(event.timeStamp);
  };

  /** A drag past an end of the log the box already stands at: down toward the head, up the tail. */
  readonly #onScrollContainerTouchMove = (event: TouchEvent): void => {
    const touchYPx = event.touches[0]?.clientY;
    const previousYPx = this.#lastTouchYPx;
    this.#lastTouchYPx = touchYPx;
    if (
      event.defaultPrevented ||
      !this.#scrollContainer ||
      previousYPx === undefined ||
      touchYPx === undefined ||
      touchYPx === previousYPx
    )
      return;
    const side = touchYPx > previousYPx ? "head" : "tail";
    if (innerBoxTakesScroll(event.target, this.#scrollContainer, side)) return;
    this.#options.noteReaderInput(event.timeStamp, side);
    if (this.#touchStartsInsideBox) {
      this.#touchStartsInsideBox = false;
      this.#options.noteTouchStart(event.timeStamp);
    }
    this.#options.reviewPullAt(side);
  };

  readonly #onScrollContainerScrollEnd = (): void => {
    this.#options.noteScrollEnd();
  };

  /** A press in the box, where a selection dragged past an edge scrolls it with no other input. */
  readonly #onScrollContainerPointerDown = (event: PointerEvent): void => {
    if (this.#pointerId !== undefined) return;
    this.#pointerId = event.pointerId;
    this.#options.notePointerDown(true);
    if (
      !event.defaultPrevented &&
      event.button === 0 &&
      event.pointerType !== "touch" &&
      this.#scrollContainer
    ) {
      this.drag.start(this.#scrollContainer);
    }
  };

  /** The press ends wherever the pointer is; a pointer moving with no button held ended it too. */
  readonly #onDocumentPointer = (event: PointerEvent): void => {
    if (this.#pointerId === undefined || this.#pointerId !== event.pointerId) return;
    if (event.type !== "pointermove" || event.buttons === 0) {
      this.#endPress();
    } else if ((event.buttons & 1) === 1) {
      this.drag.move(event);
    } else {
      this.drag.stop();
    }
  };

  readonly #endPress = (): void => {
    this.drag.stop();
    this.#pointerId = undefined;
    this.#options.notePointerDown(false);
  };

  public constructor(options: ViewportReaderInputOptions) {
    this.#options = options;
    this.drag = new SelectionDrag(options);
  }

  /** Hear the reader's input on `scrollContainer` and its document, in place of any box before. */
  public attach(scrollContainer: HTMLElement): void {
    this.detach();
    scrollContainer.addEventListener("keydown", this.#onScrollContainerKeyDown);
    scrollContainer.addEventListener("wheel", this.#onScrollContainerWheel, { passive: true });
    scrollContainer.addEventListener("touchstart", this.#onScrollContainerTouchStart, {
      passive: true,
    });
    scrollContainer.addEventListener("touchmove", this.#onScrollContainerTouchMove, {
      passive: true,
    });
    scrollContainer.addEventListener("scrollend", this.#onScrollContainerScrollEnd);
    scrollContainer.addEventListener("pointerdown", this.#onScrollContainerPointerDown);
    for (const type of POINTER_RELEASE_EVENTS) {
      scrollContainer.ownerDocument.addEventListener(type, this.#onDocumentPointer, true);
    }
    scrollContainer.ownerDocument.defaultView?.addEventListener("blur", this.#endPress);
    this.#scrollContainer = scrollContainer;
  }

  /** Stop hearing the box; a press still held on it ends with it. */
  public detach(): void {
    this.#scrollContainer?.removeEventListener("keydown", this.#onScrollContainerKeyDown);
    this.#scrollContainer?.removeEventListener("wheel", this.#onScrollContainerWheel);
    this.#scrollContainer?.removeEventListener("touchstart", this.#onScrollContainerTouchStart);
    this.#scrollContainer?.removeEventListener("touchmove", this.#onScrollContainerTouchMove);
    this.#scrollContainer?.removeEventListener("scrollend", this.#onScrollContainerScrollEnd);
    this.#scrollContainer?.removeEventListener("pointerdown", this.#onScrollContainerPointerDown);
    for (const type of POINTER_RELEASE_EVENTS) {
      this.#scrollContainer?.ownerDocument.removeEventListener(type, this.#onDocumentPointer, true);
    }
    this.#scrollContainer?.ownerDocument.defaultView?.removeEventListener("blur", this.#endPress);
    this.#endPress();
    this.#scrollContainer = undefined;
  }
}

/** Whether a key was pressed with a modifier, which makes it a chord rather than a plain key. */
function hasModifier(event: KeyboardEvent): boolean {
  return event.altKey || event.ctrlKey || event.metaKey || event.shiftKey;
}

/** Whether `event` is any of `chords`. */
function isAnyChordPress(event: KeyboardEvent, chords: readonly KeyChord[]): boolean {
  return chords.some((chord) => isChordPress(event, chord));
}

/** The side of the log a scrolling key moves the box toward, or `undefined` for another key. */
function keySideOf(key: string): WindowSide | undefined {
  switch (key) {
    case "ArrowUp":
    case "PageUp":
    case "Home":
      return "head";
    case "ArrowDown":
    case "PageDown":
    case "End":
      return "tail";
    default:
      return undefined;
  }
}

/** The document events that end a press on the box: a release, a cancel, a buttonless move. */
const POINTER_RELEASE_EVENTS = ["pointerup", "pointercancel", "pointermove"] as const;
