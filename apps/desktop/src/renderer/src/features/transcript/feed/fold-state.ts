import { TRANSCRIPT_READ_LIMIT_MAX } from "@ai-sidekicks/contracts/transcript/limits";
import { HeldValueKey, HeldValues } from "#renderer/store/session/held-values.js";
import { type TranscriptRowDensity } from "../rows/renderer.js";
import type { TranscriptWindowModel } from "../window/transcript-window.js";
import { waitsForPerson } from "../runs/heading.js";

/** The two fold sets used to draw a window, including its defaults. */
export interface RowFolds {
  readonly foldedRunGroupKeys: ReadonlySet<string>;
  readonly foldedCallRowIds: ReadonlySet<string>;
}

const GROUPS = new HeldValueKey<Map<string, boolean>>();
const CALLS = new HeldValueKey<Map<string, boolean>>();
const OUTPUTS = new HeldValueKey<Set<string>>();
const SUMMARIES = new HeldValueKey<Set<string>>();
const CARD_FOLDS = new HeldValueKey<HeldValues>();

/** A session keeps choices. Only the current visit keeps activity opened at the live end. */
export class TranscriptFoldState {
  readonly #groups: Map<string, boolean>;
  readonly #calls: Map<string, boolean>;
  readonly #openedOutputRowIds: Set<string>;
  readonly #openedSummaryRowIds: Set<string>;
  readonly #openedHere = new Set<string>();
  #drawn: RowFolds = { foldedRunGroupKeys: new Set(), foldedCallRowIds: new Set() };

  /** A card's own disclosures survive a row scrolling away, alongside the call's fold. */
  public readonly cardFolds: HeldValues;

  public constructor(kept: HeldValues) {
    this.#groups = kept.valueOf(GROUPS, () => new Map());
    this.#calls = kept.valueOf(CALLS, () => new Map());
    this.#openedOutputRowIds = kept.valueOf(OUTPUTS, () => new Set());
    this.#openedSummaryRowIds = kept.valueOf(SUMMARIES, () => new Set());
    this.cardFolds = kept.valueOf(CARD_FOLDS, () => new HeldValues());
  }

  /** A history page may stop mid-stretch. Only a verified tail gets the open default. */
  public read(model: TranscriptWindowModel, reachesTail = false): RowFolds {
    const groups = new Set<string>();
    for (const [key, folded] of this.#groups) if (folded) groups.add(key);
    for (const [key, group] of model.runGroupByHeaderKey) {
      if (
        !this.#groups.has(key) &&
        !this.#openedHere.has(key) &&
        !group.childStates.some(waitsForPerson) &&
        !(reachesTail && key === model.tailRunGroupKey)
      )
        groups.add(key);
    }
    const calls = this.#calls.size ? new Set(model.compactCallRowIds) : undefined;
    if (calls) {
      for (const [key, folded] of this.#calls) {
        if (folded) calls.add(key);
        else calls.delete(key);
      }
    }
    return {
      foldedRunGroupKeys: retainKeys(groups, this.#drawn.foldedRunGroupKeys),
      foldedCallRowIds: retainKeys(calls ?? model.compactCallRowIds, this.#drawn.foldedCallRowIds),
    };
  }

  /** Only a committed view can hold a group open. A reply must not close it mid-read. */
  public commit(model: TranscriptWindowModel, folds: RowFolds): void {
    this.#drawn = folds;
    for (const key of this.#openedHere) {
      if (!model.runGroupByHeaderKey.has(key)) this.#openedHere.delete(key);
    }
    const tail = model.tailRunGroupKey;
    if (tail !== undefined && !folds.foldedRunGroupKeys.has(tail)) this.#openedHere.add(tail);
    for (const [key, group] of model.runGroupByHeaderKey) {
      if (group.childStates.some(waitsForPerson) && !folds.foldedRunGroupKeys.has(key))
        this.#openedHere.add(key);
    }
    // Keep all choices on screen and a page of recent choices beyond it.
    trimChoices(
      this.#groups,
      (key) => model.runGroupByHeaderKey.has(key) || model.rowsByKey.has(key),
    );
    trimChoices(this.#calls, (key) => model.rowsByKey.has(key));
  }

  /** A header press and both palette commands write explicit choices, including open ones. */
  public setGroups(keys: Iterable<string>, folded: boolean): void {
    for (const key of keys) {
      this.#groups.delete(key);
      this.#groups.set(key, folded);
    }
  }

  /** Toggle the density actually drawn, including calls that arrived closed. */
  public toggleCall(rowId: string): void {
    const folded = this.#calls.get(rowId) ?? this.#drawn.foldedCallRowIds.has(rowId);
    this.#calls.delete(rowId);
    this.#calls.set(rowId, !folded);
  }

  /**
   * Draw one call's output whole rather than cut at the visible flow: what `Show all` does.
   * Answers whether it was cut, so an output already whole costs no repaint.
   */
  public openOutput(rowId: string): boolean {
    if (this.#openedOutputRowIds.has(rowId)) {
      return false;
    }
    this.#openedOutputRowIds.add(rowId);
    return true;
  }

  /** Switch between the newest lines and the whole reading of a reasoning row. */
  public toggleOutput(rowId: string): void {
    if (!this.#openedOutputRowIds.delete(rowId)) this.#openedOutputRowIds.add(rowId);
  }

  /** Open a system message's summary, or close an open one: what a press on its row does. */
  public toggleSummary(rowId: string): void {
    if (!this.#openedSummaryRowIds.delete(rowId)) {
      this.#openedSummaryRowIds.add(rowId);
    }
  }

  /** The calls whose output a person opened whole, by row id. */
  public get openedOutputRowIds(): ReadonlySet<string> {
    return this.#openedOutputRowIds;
  }

  /** The system messages whose summary a person opened, by row id. */
  public get openedSummaryRowIds(): ReadonlySet<string> {
    return this.#openedSummaryRowIds;
  }
}

/**
 * The tool card and height estimate read the same density, whether the reader changed
 * it or kept the default. The call itself determines whether it has a body to fold.
 */
export function densityFor(
  rowId: string,
  foldedCallRowIds: ReadonlySet<string>,
): TranscriptRowDensity {
  return foldedCallRowIds.has(rowId) ? "collapsed" : "expanded";
}

/** Identical membership lets an append keep the incremental fold and the prepared rows. */
function retainKeys(keys: ReadonlySet<string>, previous: ReadonlySet<string>): ReadonlySet<string> {
  if (keys === previous || keys.size !== previous.size) return keys;
  for (const key of keys) if (!previous.has(key)) return keys;
  return previous;
}

function trimChoices(choices: Map<string, boolean>, isHeld: (key: string) => boolean): void {
  if (choices.size <= TRANSCRIPT_READ_LIMIT_MAX) return;
  const outside = Array.from(choices.keys()).filter((key) => !isHeld(key));
  for (let index = 0; index < outside.length - TRANSCRIPT_READ_LIMIT_MAX; index++) {
    choices.delete(outside[index]!);
  }
}
