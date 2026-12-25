// A long text held as pieces of bounded length, so work on the page's thread reads it a piece at a
// time and no task grows with the text. Pieces are joined only by concatenation, which the engine
// keeps as links to the pieces rather than copying them, and move to and from a worker as UTF-8
// bytes, each piece encoded or decoded in a step of its own, the buffers moved rather than copied.

import { startSlice, workInSlices } from "../work-slices.js";

/** A text, and the same text in pieces of at most `TEXT_PIECE_LENGTH` code units. */
export interface PiecedText {
  /** The pieces joined: never read whole on the page's thread, whose task would grow with it. */
  readonly text: string;
  readonly pieces: readonly string[];
}

/**
 * The most UTF-16 code units one piece holds. Measured on a loaded machine, a 10 MB text took
 * 19 ms to encode as UTF-8 and 9 ms to decode, so a piece of 64 Ki units takes about 0.1 ms.
 */
export const TEXT_PIECE_LENGTH = 65_536;

/**
 * `text` in pieces of at most `pieceLength` code units, cut never between the two halves of a
 * surrogate pair, so each piece encodes alone. `text` is read in cuts, which copy nothing of a
 * text held whole.
 */
export function piecesOf(text: string, pieceLength: number = TEXT_PIECE_LENGTH): string[] {
  const pieces: string[] = [];
  let start = 0;
  while (start < text.length) {
    let end = Math.min(start + pieceLength, text.length);
    if (end < text.length && isHighSurrogate(text.charCodeAt(end - 1))) {
      end -= 1;
    }
    pieces.push(text.slice(start, end));
    start = end;
  }
  return pieces;
}

/** `text` and its pieces, cut as `piecesOf` cuts them, for a text held whole. */
export function piecedTextOf(text: string): PiecedText {
  return { text, pieces: piecesOf(text) };
}

/**
 * `texts` joined, in pieces of at most `TEXT_PIECE_LENGTH` code units: a long text cut as
 * `piecesOf` cuts it, and short ones run together into one piece, so many short texts go in few.
 */
export function joinIntoPieces(texts: Iterable<string>): PiecedText {
  const joining = new PieceJoining();
  for (const text of texts) {
    joining.add(text);
  }
  return joining.joined();
}

/**
 * `texts` joined into pieces as `joinIntoPieces` joins them, read a few texts a slice: at once
 * when they are all read inside the calling task's slice, else in slices in `view`. For texts
 * made as they are read, each short, so neither making nor joining them grows a task; one that
 * throws throws, or rejects once a slice has been waited on.
 */
export function joinIntoPiecesInSlices(
  texts: Iterable<string>,
  view: Window,
): PiecedText | Promise<PiecedText> {
  const joining = new PieceJoining();
  const iterator = texts[Symbol.iterator]();
  const joinWhile = (hasTime: () => boolean): boolean => {
    for (;;) {
      const next = iterator.next();
      if (next.done === true) {
        return true;
      }
      joining.add(next.value);
      if (!hasTime()) {
        return false;
      }
    }
  };
  return joinWhile(startSlice())
    ? joining.joined()
    : workInSlices(view, joinWhile, () => false).then(() => joining.joined());
}

/** `pieces` joined, linked rather than copied. */
export function joinPieces(pieces: readonly string[]): string {
  let text = "";
  for (const piece of pieces) {
    text += piece;
  }
  return text;
}

/**
 * The text `texts` join to, as the UTF-8 bytes of each piece of each of them, all at once, for a
 * worker's own thread.
 */
export function encodeTextPieces(texts: readonly string[]): ArrayBuffer[] {
  return Array.from(encodedPiecesOf(texts));
}

/** The text the UTF-8 pieces in `buffers` hold, all at once, for a worker's own thread. */
export function decodeTextPieces(buffers: readonly ArrayBuffer[]): string {
  return joinPieces(buffers.map(decodeTextPiece));
}

/** Decode a complete internal UTF-8 chunk. U+FEFF at any boundary is part of the string. */
export function decodeTextPiece(bytes: ArrayBuffer | Uint8Array): string {
  return UTF8_DECODER.decode(bytes);
}

/** The UTF-8 bytes of each of `pieces`, encoded a few pieces a slice in `view`. */
export async function encodePiecesInSlices(
  pieces: readonly string[],
  view: Window,
): Promise<ArrayBuffer[]> {
  const buffers: ArrayBuffer[] = [];
  const source = encodedPiecesOf(pieces);
  await workInSlices(
    view,
    (hasTime) => {
      do {
        const next = source.next();
        if (next.done) return true;
        buffers.push(next.value);
      } while (hasTime());
      return false;
    },
    () => false,
  );
  return buffers;
}

/** The text the UTF-8 pieces in `buffers` hold, each decoded in a slice in `view`. */
export async function decodePiecesInSlices(
  buffers: readonly ArrayBuffer[],
  view: Window,
): Promise<PiecedText> {
  const pieces: string[] = [];
  await workInSlices(
    view,
    (hasTime) => {
      while (pieces.length < buffers.length) {
        pieces.push(decodeTextPiece(buffers[pieces.length]!));
        if (!hasTime()) {
          break;
        }
      }
      return pieces.length === buffers.length;
    },
    () => false,
  );
  return { text: joinPieces(pieces), pieces };
}

/** Whether a UTF-16 code unit is the first half of a surrogate pair. */
export function isHighSurrogate(codeUnit: number): boolean {
  return codeUnit >= 0xd800 && codeUnit <= 0xdbff;
}

/** Whether a UTF-16 code unit is the second half of a surrogate pair. */
export function isLowSurrogate(codeUnit: number): boolean {
  return codeUnit >= 0xdc00 && codeUnit <= 0xdfff;
}

/** Every piece is decoded in full, with no stream state between calls. */
const UTF8_DECODER = new TextDecoder("utf-8", { ignoreBOM: true, fatal: true });

/** Stateless, so one encoder serves every caller. */
const UTF8_ENCODER = new TextEncoder();

/** A surrogate pair can straddle the texts supplied by two different sources. */
function* encodedPiecesOf(texts: readonly string[]): Generator<ArrayBuffer, void> {
  let high = "";
  for (const text of texts) {
    for (const piece of piecesOf(text)) {
      let start = 0;
      if (high !== "") {
        start = isLowSurrogate(piece.charCodeAt(0)) ? 1 : 0;
        yield utf8BytesOf(high + piece.slice(0, start));
        high = "";
      }
      let end = piece.length;
      if (isHighSurrogate(piece.charCodeAt(end - 1))) {
        end -= 1;
        high = piece.slice(end);
      }
      if (end > start) yield utf8BytesOf(piece.slice(start, end));
    }
  }
  if (high !== "") yield utf8BytesOf(high);
}

/** The UTF-8 bytes of `piece`, in a buffer of their own that can be moved. */
function utf8BytesOf(piece: string): ArrayBuffer {
  return UTF8_ENCODER.encode(piece).buffer as ArrayBuffer;
}

/** Texts run together into pieces of at most `TEXT_PIECE_LENGTH` code units as they are added. */
class PieceJoining {
  readonly #pieces: string[] = [];
  /** The texts the piece being filled runs together. */
  #pieceTexts: string[] = [];
  #pieceLength = 0;

  public add(text: string): void {
    for (const cut of piecesOf(text)) {
      if (this.#pieceLength + cut.length > TEXT_PIECE_LENGTH) {
        this.#endPiece();
      }
      this.#pieceTexts.push(cut);
      this.#pieceLength += cut.length;
    }
  }

  public joined(): PiecedText {
    if (this.#pieceLength > 0) {
      this.#endPiece();
    }
    return { text: joinPieces(this.#pieces), pieces: this.#pieces };
  }

  /**
   * Ends the piece being filled as one flat string: the many short texts it ran together are let
   * go young, where links to each would keep every one of them alive as long as the piece.
   */
  #endPiece(): void {
    this.#pieces.push(this.#pieceTexts.join(""));
    this.#pieceTexts = [];
    this.#pieceLength = 0;
  }
}
