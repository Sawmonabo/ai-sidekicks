import type { Clock } from "#renderer/lib/clock.js";
import type { StreamedText } from "#renderer/store/session/apply/streamed-rows.js";
import {
  DEFAULT_BLOCK_TYPOGRAPHY,
  estimateBlockHeightPx,
  lineLengthsOf,
} from "../rows/markdown/block-window/estimate.js";
import {
  MAX_REVEAL_WORDS_PER_SECOND,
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

  public constructor(reply: LiveReply, alreadyDrawn: number) {
    this.reply = reply;
    this.#started = reply.clock.now();
    this.#lastArrival = this.#started;
    this.#lastFrame = this.#started;
    this.#lastLength = alreadyDrawn;
  }

  /** Time available since the last drain, before the first pass spends any of it. */
  public get frameIntervalMs(): number {
    return this.reply.clock.now() - this.#lastFrame;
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
    const sample = body.slice(this.#lastLength, this.#lastLength + revealCharacterLimit(32) * 2);
    let count = 0;
    for (const word of words.segment(sample)) {
      if (word.isWordLike) count += 1;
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
    const backlog = rope.lookahead(Math.max(share, revealCharacterLimit(32)) * 2);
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
    if (this.#credit < 1) return 0;
    let taken = 0;
    let end = Math.min(share, backlog.length);
    for (const segment of words.segment(backlog)) {
      if (segment.index >= end) break;
      if (!segment.isWordLike) continue;
      if (
        taken >= Math.floor(this.#credit) ||
        (taken > 0 && segment.index + segment.segment.length > share)
      ) {
        end = segment.index;
        break;
      }
      taken += 1;
    }
    this.#credit = Math.max(0, this.#credit - Math.max(taken, 1));
    const revealed = rope.advance(end);
    if (rope.isSettled) {
      this.#credit = 0;
      this.#pendingSince = undefined;
    }
    return revealed;
  }
}
