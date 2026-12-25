// The pieces of a late copy, its text and formatted flavor or its picture's PNG bytes, held by
// whoever answers the page's clipboard calls until the write that names the copy joins them: main,
// or a fixture standing in for it. One copy is held for each clipboard, so a copy for the selection
// clipboard and one for the system clipboard never let each other go.

import type { ClipboardContent, ClipboardPiece } from "./preload-api.js";

/** The pieces held for one late copy, each flavor's in the order they were sent. */
export interface HeldClipboardCopy<Owner = undefined> {
  readonly owner: Owner;
  readonly copyId: string;
  readonly text: readonly string[];
  readonly html: readonly string[];
  readonly png: readonly Uint8Array<ArrayBuffer>[];
}

/** A snapshot reserves its clipboard before any asynchronous reading or piece delivery. */
export class ClipboardPieces<Owner = undefined> {
  #systemCopy: MutableClipboardCopy<Owner> | undefined;
  #selectionCopy: MutableClipboardCopy<Owner> | undefined;

  /** Retires the previous copy. A name active on either clipboard cannot be claimed again. */
  public begin(
    copyId: string,
    clipboard: "selection" | undefined,
    owner: Owner,
  ): HeldClipboardCopy<Owner> {
    if (this.#copyNamed(copyId) !== undefined) {
      throw new Error("A clipboard copy is already held under that name.");
    }
    const copy: MutableClipboardCopy<Owner> = { copyId, owner, text: [], html: [], png: [] };
    this.#hold(clipboard, copy);
    return copy;
  }

  /** The current request, also its identity across waits, until it is replaced or dropped. */
  public heldFor(clipboard: "selection" | undefined): HeldClipboardCopy<Owner> | undefined {
    return clipboard === undefined ? this.#systemCopy : this.#selectionCopy;
  }

  /**
   * Takes one piece. Throws for a piece naming a copy not held for its clipboard, which leaves the
   * held copy standing, or one out of its flavor's order, which lets the held copy go, since a copy
   * missing a piece would look whole.
   */
  public take(piece: ClipboardPiece): void {
    const { copyId, index, clipboard } = piece;
    const copy = this.#copyNamed(copyId);
    if (copy === undefined || copy !== this.heldFor(clipboard)) {
      throw new Error("A clipboard piece names a copy that is not held.");
    }
    if (
      index !== copy[piece.flavor].length ||
      (piece.flavor === "png" ? copy.text.length > 0 : copy.png.length > 0) ||
      (piece.flavor === "html" && copy.text.length === 0)
    ) {
      this.#hold(clipboard, undefined);
      throw new Error("A clipboard piece came out of order.");
    }
    if (piece.flavor === "png") {
      copy.png.push(piece.piece);
    } else {
      copy[piece.flavor].push(piece.piece);
    }
  }

  /** Lets the copy `copyId` names go, when it is held for either clipboard. */
  public drop(copyId: string): void {
    if (this.#systemCopy?.copyId === copyId) {
      this.#systemCopy = undefined;
    }
    if (this.#selectionCopy?.copyId === copyId) {
      this.#selectionCopy = undefined;
    }
  }

  /**
   * What the copy `copyId` names puts on the clipboard, its pieces joined: its picture, or its text
   * and its formatted flavor when pieces of one were sent. Throws for a copy not held.
   */
  public contentOf(copyId: string): ClipboardContent {
    const copy = this.#copyNamed(copyId);
    if (copy === undefined) {
      throw new Error("A clipboard piece names a copy that is not held.");
    }
    const { text, html, png } = copy;
    if (png.length > 0) {
      const joined = new Uint8Array(png.reduce((length, piece) => length + piece.length, 0));
      let offset = 0;
      for (const piece of png) {
        joined.set(piece, offset);
        offset += piece.length;
      }
      return { png: joined };
    }
    return html.length === 0
      ? { text: text.join("") }
      : { text: text.join(""), html: html.join("") };
  }

  #hold(clipboard: "selection" | undefined, copy: MutableClipboardCopy<Owner> | undefined): void {
    if (clipboard === undefined) {
      this.#systemCopy = copy;
    } else {
      this.#selectionCopy = copy;
    }
  }

  #copyNamed(copyId: string): MutableClipboardCopy<Owner> | undefined {
    return this.#systemCopy?.copyId === copyId
      ? this.#systemCopy
      : this.#selectionCopy?.copyId === copyId
        ? this.#selectionCopy
        : undefined;
  }
}

/** A copy held, its flavors' pieces growing as they arrive. */
interface MutableClipboardCopy<Owner> extends HeldClipboardCopy<Owner> {
  readonly text: string[];
  readonly html: string[];
  readonly png: Uint8Array<ArrayBuffer>[];
}
