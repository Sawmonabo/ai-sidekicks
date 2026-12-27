import type { Clock } from "#renderer/lib/clock.js";
import type { StreamedText } from "#renderer/store/session/apply/streamed-rows.js";
import {
  DEFAULT_BLOCK_TYPOGRAPHY,
  estimateBlockHeightPx,
  lineLengthsOf,
} from "../rows/markdown/block-window/estimate.js";
import {
  MAX_REVEAL_WORDS_PER_SECOND,
  REVEAL_GATE_TAIL_CHARACTERS,
  REVEAL_CATCH_UP_MULTIPLIER,
  revealCharacterLimit,
} from "./caps.js";
import type { RevealTextRope } from "./text-rope.js";

const words = new Intl.Segmenter(undefined, { granularity: "word" });
const BOOTSTRAP_MS = 250;
const CATCH_UP_AFTER_MS = 120;
const CALM_MS = 250;

/** One live source and the view that measures its backlog. */
export interface LiveReply {
  readonly body: StreamedText;
  readonly clock: Clock;
  readonly wholeWords: boolean;
  readonly readWidthPx: () => number | undefined;
}

/** The wire's rolling word rate, shared by both passes of one frame's character allocation. */
export class WordPace {
  public readonly reply: LiveReply;
  readonly #started: number;
  #lastArrival: number;
  #lastFrame: number;
  #lastLength: number;
  #pendingSince: number | undefined;
  #catchUpUntil = 0;
  #elapsedMs = 0;
  #wordCount = 0;
  #credit = 1;
  #firstWordPending: boolean;
  // An overlong word can consume several frame allocations before any of it
  // reaches the screen. Retain only its length, never a second copy of the text.
  #charged = 0;

  public constructor(reply: LiveReply, alreadyDrawn: number) {
    this.reply = reply;
    this.#firstWordPending = reply.wholeWords && alreadyDrawn === 0;
    this.#started = reply.clock.now();
    this.#lastArrival = this.#started;
    this.#lastFrame = this.#started;
    this.#lastLength = alreadyDrawn;
  }

  /** Time available since the last drain, before the first pass spends any of it. */
  public get frameIntervalMs(): number {
    return this.reply.clock.now() - this.#lastFrame;
  }

  /** Leading whitespace or Markdown punctuation does not spend the first word's turn. */
  public get firstWordPending(): boolean {
    return this.#firstWordPending;
  }

  /** Once the wire ends inside a word, wait for its continuation or the row's close. */
  public waitingForBoundary(rope: RevealTextRope): boolean {
    return (
      !this.reply.body.isComplete &&
      this.#charged > 0 &&
      this.#charged === rope.pendingCharacterCount
    );
  }

  /** An immediate reveal drains any partly charged word as well. */
  public finish(rope: RevealTextRope): number {
    this.#charged = 0;
    this.#pendingSince = undefined;
    if (rope.sourceLength > 0) this.#firstWordPending = false;
    return rope.advance(rope.pendingCharacterCount);
  }

  /** Count just the arriving text. A large dump cannot raise the rate beyond its ceiling. */
  public arrive(rope: RevealTextRope): void {
    const { body, clock } = this.reply;
    if (body.length === this.#lastLength) return;
    const now = clock.now();
    if (this.#lastLength === rope.length) {
      this.#pendingSince = now;
      this.#lastFrame = now;
    }
    const start = Math.max(0, this.#lastLength - REVEAL_GATE_TAIL_CHARACTERS);
    const sample = body.slice(start, this.#lastLength + revealCharacterLimit(32) * 2);
    let count = 0;
    for (const word of words.segment(sample)) {
      if (word.isWordLike && start + word.index >= this.#lastLength) count += 1;
    }
    this.#elapsedMs += Math.min(count > 10 ? 1_000 : BOOTSTRAP_MS, now - this.#lastArrival);
    this.#wordCount += count;
    this.#lastArrival = now;
    this.#lastLength = body.length;
  }

  /** Spend whole words with their punctuation. A single long word can span a frame's share. */
  public advance(rope: RevealTextRope, share: number): number {
    const { clock, body, readWidthPx } = this.reply;
    const now = clock.now();
    // Start with enough already charged text to recognize a continuation. A
    // long token costs the same bounded scan on its last frame as on its first.
    const charged = this.#charged;
    const start = Math.max(0, charged - REVEAL_GATE_TAIL_CHARACTERS);
    const backlog = body.slice(
      rope.length + start,
      rope.length + charged + Math.max(share, revealCharacterLimit(32)) * 2,
    );
    const type = { ...DEFAULT_BLOCK_TYPOGRAPHY, widthPx: readWidthPx() };
    const lines = estimateBlockHeightPx(lineLengthsOf(backlog), false, type) / type.lineHeightPx;
    if (lines >= 8 || now - (this.#pendingSince ?? now) >= CATCH_UP_AFTER_MS) {
      this.#catchUpUntil = now + CALM_MS;
    }
    const observed =
      now - this.#started < BOOTSTRAP_MS
        ? 8
        : Math.max(
            40,
            Math.min(
              MAX_REVEAL_WORDS_PER_SECOND,
              (1_000 * this.#wordCount) / Math.max(BOOTSTRAP_MS, this.#elapsedMs),
            ),
          );
    const rate = Math.max(body.isComplete ? 80 : 0, observed);
    const gear = now < this.#catchUpUntil ? REVEAL_CATCH_UP_MULTIPLIER : 1;
    this.#credit += (Math.min(now - this.#lastFrame, CATCH_UP_AFTER_MS) * rate * gear) / 1_000;
    this.#lastFrame = now;
    if (this.#credit < 1 || share <= 0) return 0;
    let taken = 0;
    const ceiling = Math.min(charged + share, rope.pendingCharacterCount);
    let end = ceiling;
    for (const segment of words.segment(backlog)) {
      const from = start + segment.index;
      if (from >= ceiling) break;
      if (!segment.isWordLike) continue;
      const to = from + segment.segment.length;
      if (to < charged) continue;
      if (taken >= Math.floor(this.#credit)) {
        end = from;
        break;
      }
      const open =
        to === start + backlog.length && (to < body.length - rope.length || !body.isComplete);
      if (this.reply.wholeWords && (open || to > ceiling)) {
        if (from > charged || taken > 0) {
          end = from;
          break;
        }
        this.#charged = Math.min(to, ceiling);
        return this.#charged - charged;
      }
      if (taken > 0 && to > ceiling) {
        end = from;
        break;
      }
      taken += 1;
    }
    this.#charged = 0;
    if (taken > 0) this.#firstWordPending = false;
    if (!this.#firstWordPending) this.#credit = Math.max(0, this.#credit - Math.max(taken, 1));
    const revealed = rope.advance(end, this.reply.wholeWords ? clock : undefined);
    if (rope.isSettled) {
      this.#credit = this.#firstWordPending ? 1 : 0;
      this.#pendingSince = undefined;
    }
    return revealed - charged;
  }
}
