import type { GitDiffReadRequest } from "@ai-sidekicks/contracts/git/local";
import {
  isReviewKey as isKey,
  reviewOpening,
  REVIEW_RECORD as RECORD,
} from "#renderer/services/daemon/session/review-opening.js";
import { KeyBoundHolder } from "#renderer/lib/key-bound-holder.js";
import { wideHashOf } from "#renderer/lib/text/hash.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import type { CloudTaskComparisonRef } from "#renderer/routing/panes/address.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { PERSISTENCE_RECORD_BYTE_CAP } from "#renderer/store/persistence/caps.js";
import { DurableViewState } from "#renderer/store/persistence/durable-view-state.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import type { PictureRequest } from "#renderer/store/window/pane-open-requests.js";
import type { RestoredReview } from "#renderer/store/window/store.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import { measureRecordByteLength } from "#renderer/store/persistence/value-classes.js";
import type { CheckoutComparison } from "#renderer/store/review-comparison.js";
import type { DiffModel } from "./model.js";
import { mergeIntervals, type DiffGapExpansion, type GapInterval } from "./rows/model.js";

/** One window owner for the split mode and the file list. */
export type Preferences = { readonly split: boolean; readonly hideFiles: boolean };
/** Initial preferences before the window loads a saved choice. */
export const DEFAULTS: Preferences = { split: false, hideFiles: false };
/** Keep one preference record for each live UI store. */
export const preferencesHolder: KeyBoundHolder<
  UiStateStore,
  DurableViewState<Preferences>
> = new KeyBoundHolder(
  (store: UiStateStore) =>
    new DurableViewState<Preferences>({
      store,
      key: "diff-view",
      valueClass: "preference",
      initial: DEFAULTS,
      narrow: (value) =>
        isWireRecord(value) &&
        typeof value["split"] === "boolean" &&
        typeof value["hideFiles"] === "boolean"
          ? { split: value["split"], hideFiles: value["hideFiles"] }
          : undefined,
    }),
);

// A boolean is the session's one choice for a path. A second comparison that saw
// that path needs only a membership marker to recognize a later removal.
const ALSO_PRESENT = 0;

/** A comparison's UI choices. Only identifiers, flags and row coordinates go to disk. */
export type ReviewLayout = Readonly<Record<string, string | number | boolean>>;

/** One window's reading preferences and the active session's saved comparisons. */
export interface ReviewView {
  readonly store: UiStateStore;
  readonly history: ReviewHistory | undefined;
  readonly openPicture?: (name: string, read: PictureRequest["read"]) => void;
  readonly restoredReview?: RestoredReview | undefined;
  readonly bridge: PlatformBridge;
}

/** The source which actually supplied a Review pane. Transcript patches have no such source. */
export type ReviewSource = GitDiffReadRequest | CloudTaskComparisonRef;

/** Local to one session and device. Patches, paths, branch names and grants stay out of storage. */
export class ReviewHistory {
  readonly #partition: string;
  readonly #state: DurableViewState<History>;
  #folds: ReviewLayout | undefined;

  public constructor(store: UiStateStore, sessionId: string) {
    this.#partition = sessionId;
    this.#state = new DurableViewState<History>({
      store,
      key: RECORD,
      partition: sessionId,
      valueClass: "layout",
      initial: {},
      narrow: (raw) => {
        if (!isWireRecord(raw)) return;
        const history: Record<string, ReviewLayout> = {};
        for (const [key, entry] of Object.entries(raw)) {
          if (!isWireRecord(entry) || (key !== "opening" && !isKey(key))) continue;
          if (key === "opening") {
            history[key] = reviewOpening(entry);
            continue;
          }
          const values: Record<string, string | number | boolean> = {};
          for (const [name, field] of Object.entries(entry)) {
            if (
              (typeof field === "string" &&
                isKey(field) &&
                (name === "selected" || name === "anchor")) ||
              (typeof field === "number" &&
                Number.isSafeInteger(field) &&
                (name === "line" ||
                  name === "hunk" ||
                  (field >= 0 && (name === "within" || name === "piece" || name === "gapStart")) ||
                  (field > 0 && gapAddress(name)))) ||
              ((typeof field === "boolean" || field === ALSO_PRESENT) && isKey(name))
            )
              values[name] = field;
          }
          history[key] = values;
        }
        return history;
      },
    });
  }

  /** Hydrate before choosing a default comparison or applying a remembered fold. */
  public async open(): Promise<ReviewHistory> {
    await pendingSaves.beforeLayoutRead(this.#partition);
    await this.#state.hydrate();
    return this;
  }

  /** A stored branch or request is only a hint to match against a current service listing. */
  public get opening(): ReviewLayout {
    return this.#state.value["opening"] ?? {};
  }

  /** Commit selection lasts only until the next reload or scope change. */
  public rememberScope(comparison: CheckoutComparison, diff?: DiffModel): void {
    const previous = this.opening;
    const base =
      comparison.scope === "branch" && diff
        ? wideHashOf([comparison.base ?? diff.baseRef])
        : previous["base"];
    const request =
      comparison.scope === "changeRequest" ? comparison.changeRequestNumber : undefined;
    const requestKey =
      comparison.scope === "changeRequest" ? wideHashOf([comparison.requestUrl]) : undefined;
    if (
      previous["requestKey"] === requestKey &&
      previous["scope"] === comparison.scope &&
      previous["base"] === base &&
      previous["request"] === request
    )
      return;
    this.keep("opening", {
      scope: comparison.scope,
      ...(typeof base === "string" && { base }),
      ...(request !== undefined && { request }),
      ...(requestKey && { requestKey }),
    });
  }

  /** The last committed snapshot for this particular comparison. */
  public layout(key: string): ReviewLayout {
    return this.#state.value[key] ?? {};
  }

  /** Index the session's fold choices once for all files in a render. */
  public get folds(): ReviewLayout {
    if (!this.#folds) {
      const folds: Record<string, boolean> = {};
      for (const entry of Object.values(this.#state.value)) {
        for (const [path, value] of Object.entries(entry)) {
          if (typeof value === "boolean" && isKey(path)) folds[path] = value;
        }
      }
      this.#folds = folds;
    }
    return this.#folds;
  }

  /** Keep the most recent comparisons within one session record, newest first. */
  public keep(
    key: string,
    layout: ReviewLayout,
    files?: ReadonlySet<string>,
    changed?: Readonly<Record<string, boolean>>,
  ): void {
    const previous = this.#state.value;
    const held = this.layout(key);
    if (
      Object.keys(held).length === Object.keys(layout).length &&
      Object.entries(layout).every(([name, value]) => held[name] === value)
    )
      return;
    const next: Record<string, ReviewLayout> = { opening: this.opening, [key]: layout };
    for (const [name, entry] of Object.entries(previous)) {
      if (name === key || name === "opening") continue;
      if (!files && !changed) {
        next[name] = entry;
        continue;
      }
      const retained = { ...entry };
      for (const path of Object.keys(entry)) {
        if (!isKey(path) || gapAddress(path)) continue;
        // Only a comparison that used to contain a path can retire it everywhere.
        if (files && held[path] !== undefined && !files.has(path)) delete retained[path];
        else if (
          typeof changed?.[path] === "boolean" ||
          (files && typeof layout[path] === "boolean")
        )
          retained[path] = ALSO_PRESENT;
      }
      if (Object.keys(retained).length) next[name] = retained;
    }
    this.#folds = undefined;
    void pendingSaves.writing(
      this.#state.commit(boundedHistory(this.#partition, next)),
      this.#partition,
    );
  }
}

/** The reader's position and file choices share a record. Each writer preserves the other. */
export class ReviewVisit {
  readonly #history: ReviewHistory | undefined;
  readonly #key: string;

  public constructor(history: ReviewHistory | undefined, key: string) {
    this.#history = history;
    this.#key = key;
  }

  /** The latest snapshot, including an in-flight save from a closing pane. */
  public get layout(): ReviewLayout {
    return this.#history?.layout(this.#key) ?? {};
  }

  /** Explicit folds follow their paths throughout one session. */
  public get folds(): ReviewLayout {
    return this.#history?.folds ?? {};
  }

  /** Replace the current position while preserving the choice of files and folds. */
  public rememberPosition(position: ReviewLayout): void {
    const {
      anchor: _anchor,
      line: _line,
      hunk: _hunk,
      within: _within,
      piece: _piece,
      gapStart: _gapStart,
      ...choices
    } = this.layout;
    this.#history?.keep(this.#key, { ...position, ...choices });
  }

  /** Selection changes do not enumerate the session's fold choices. */
  public rememberSelection(selected: string | undefined): void {
    if (this.layout["selected"] === selected) return;
    const { selected: _selected, ...rest } = this.layout;
    this.#history?.keep(this.#key, selected ? { selected, ...rest } : rest);
  }

  /** Prune absent paths and preserve the top line only if its file still exists. */
  public rememberFiles(
    files: ReadonlySet<string> | undefined,
    choices: ReviewLayout,
    changed: Readonly<Record<string, boolean>>,
  ): void {
    const previous = this.layout;
    const { anchor, line, hunk, within, piece, gapStart } = previous;
    const folds: Record<string, string | number | boolean> = { ...changed };
    // Before the directory is known, only keep confirmed membership.
    for (const [path, folded] of Object.entries(files ? this.folds : previous)) {
      if (isKey(path) && (!files || files.has(path))) folds[path] ??= folded;
    }
    this.#history?.keep(
      this.#key,
      {
        ...(typeof anchor === "string" &&
          (!files || files.has(anchor)) && {
            anchor,
            ...(line !== undefined && { line }),
            ...(hunk !== undefined && { hunk }),
            ...(within !== undefined && { within }),
            ...(piece !== undefined && { piece }),
            ...(gapStart !== undefined && { gapStart }),
          }),
        ...choices,
        ...folds,
        ...Object.fromEntries(Object.entries(previous).filter(([field]) => gapAddress(field))),
      },
      files,
      changed,
    );
  }

  /** Restore compact intervals, never any file text or read grants. */
  public get gaps(): DiffGapExpansion {
    const intervals = new Map<string, GapInterval[]>();
    for (const [field, end] of Object.entries(this.layout)) {
      const address = gapAddress(field);
      if (!address || typeof end !== "number" || end <= address.start) continue;
      const rows = intervals.get(address.key) ?? [];
      rows.push({ start: address.start, end });
      intervals.set(address.key, rows);
    }
    return new Map([...intervals].map(([key, spans]) => [key, mergeIntervals(spans)]));
  }

  public rememberGaps(gaps: DiffGapExpansion): void {
    const held = Object.entries(this.layout).filter(([field]) => !gapAddress(field));
    const saved = Object.fromEntries(held);
    for (const [key, intervals] of gaps) {
      for (const interval of intervals)
        saved[`gap:${String(interval.start)}:${key}`] = interval.end;
    }
    this.#history?.keep(this.#key, saved);
  }
}

/** Keep moving tips in the same view, isolating distinct checkouts, commits and snapshots. */
export function comparisonKey(model: DiffModel, source: ReviewSource | undefined): string {
  if (!source) return wideHashOf([model.baseRef, model.headRef]);
  if ("kind" in source) return wideHashOf([source.kind, source.id, String(source.attempt)]);
  const { scope } = source;
  if (scope === "workflowRun") {
    return wideHashOf([
      scope,
      source.workflowRunId,
      JSON.stringify(source.from),
      JSON.stringify(source.to),
    ]);
  }
  const checkout = JSON.stringify([model.checkout?.workspaceId, model.checkout?.version]);
  if (scope === "changes") return wideHashOf([scope, checkout]);
  return wideHashOf([
    scope,
    checkout,
    source.commitId ?? "",
    source.range?.headCommitId ?? "",
    source.range?.baseCommitId ?? "",
    ...(scope === "branch"
      ? [source.base ?? model.baseRef, model.headRef]
      : [String(source.changeRequestNumber), source.requestUrl]),
  ]);
}

type History = Readonly<Record<string, ReviewLayout>>;

function boundedHistory(partition: string, history: History): History {
  if (measureRecordByteLength(partition, RECORD, "layout", history) <= PERSISTENCE_RECORD_BYTE_CAP)
    return history;
  const kept: Record<string, Record<string, string | number | boolean>> = {};
  let bytes = measureRecordByteLength(partition, RECORD, "layout", kept);
  // Reserve the opening, selected path and position before fitting fold choices.
  for (const priority of ["navigation", "choice", "membership", "gap"]) {
    for (const [key, entry] of Object.entries(history)) {
      for (const [name, value] of Object.entries(entry)) {
        const kind = gapAddress(name)
          ? "gap"
          : !isKey(name)
            ? "navigation"
            : value === ALSO_PRESENT
              ? "membership"
              : "choice";
        if (kind !== priority) continue;
        const existing = kept[key];
        // Each pair of outer braces becomes at most one comma in its parent.
        const extra = existing
          ? measureRecordByteLength("", "", "", { [name]: value }) - 1
          : measureRecordByteLength("", "", "", { [key]: { [name]: value } }) - 1;
        if (bytes + extra > PERSISTENCE_RECORD_BYTE_CAP) return kept;
        bytes += extra;
        (kept[key] ??= {})[name] = value;
      }
    }
  }
  return kept;
}

function gapAddress(field: string): { start: number; key: string } | undefined {
  if (!field.startsWith("gap:")) return;
  const split = field.indexOf(":", 4);
  if (split <= 4) return;
  const start = Number(field.slice(4, split));
  const key = field.slice(split + 1);
  if (Number.isSafeInteger(start) && start >= 0 && isKey(key)) return { start, key };
}
