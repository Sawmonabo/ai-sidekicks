// The console shares its editing buffers across windows. New picks and unanswered starts survive
// an empty line and leave with the view's draft at promotion or eviction.

import type { UnsentEdit } from "#renderer/components/UnsentText/UnsentText.js";
import { Emitter } from "#renderer/lib/emitter.js";
import type { DraftEdit } from "./session/composer-requests.js";
import type { DraftCaret } from "./session/sent-messages.js";
import { HeldValueKey, HeldValues } from "./session/held-values.js";

/** Read the editors' own drafts, including while no pane can edit their original targets. */
class RecoverableEdits {
  readonly #readers: (() => UnsentEdit[])[] = [];
  readonly #changes = new Emitter<void>("recoverable edits");
  #snapshot: readonly UnsentEdit[] | undefined;

  public readonly subscribe = (notify: () => void): (() => void) => this.#changes.subscribe(notify);
  public readonly snapshot = (): readonly UnsentEdit[] =>
    (this.#snapshot ??= this.#readers.flatMap((read) => read()));

  public register(read: () => UnsentEdit[], subscribe: (notify: () => void) => void): void {
    this.#readers.push(read);
    subscribe(() => {
      this.#snapshot = undefined;
      this.#changes.emit();
    });
  }
}

/** Input beyond the line itself, such as files still being copied into a draft. */
interface TemporaryInput {
  isSending?: () => boolean;
  hasChanges?: () => boolean;
  /** Each session-owned editor registers once when its held value is created. */
  readonly edits: (() => readonly string[])[];
  readonly recovery: RecoverableEdits;
  draft?: () => string | undefined;
}

const TEMPORARY_INPUT = new HeldValueKey<TemporaryInput>();

/** One composer's unsent text, keyed by the view that owns the composer. */
export interface DraftEntry {
  readonly draftKey: string;
  readonly text: string;
  readonly updatedAt: number;
  /** Range of the previous line replaced by this edit, when the input identified it. */
  readonly replaced?: { readonly start: number; readonly end: number };
}

/** How a draft store reads time and how many drafts it holds. */
export interface DraftStoreOptions {
  /**
   * The reading used to stamp edits and order eviction.
   */
  readonly now?: () => number;
  /**
   * Ceiling on cached drafts. Active and unsaved lines are retained separately.
   *
   * Required and supplied by the caller, whose home is `store/persistence/caps.ts`; a default
   * here would be a second home for one number. At least one, checked at construction: zero
   * would evict every write's own entry, so no draft would ever stick.
   */
  readonly maximumDraftCount: number;
}

/** A frozen session shows recoverable drafts separately with their own discard actions. */
export type UnsentScope = "all" | "copyOnly";

/** In-memory editing buffers. A mounted session saves its line through the daemon. */
export class DraftStore {
  readonly #draftsByKey = new Map<
    string,
    {
      readonly entry?: DraftEntry;
      readonly values?: HeldValues;
      readonly updatedAt: number;
    }
  >();
  readonly #subscribersByKey = new Map<string, Set<(draft: DraftEntry | undefined) => void>>();
  readonly #retained = new Map<string, () => void>();
  readonly #savedLines = new WeakSet<DraftEntry>();
  readonly #selections = new WeakMap<DraftEntry, DraftCaret>();
  readonly #now: () => number;
  readonly #maximumDraftCount: number;

  public constructor(options: DraftStoreOptions) {
    if (!Number.isInteger(options.maximumDraftCount) || options.maximumDraftCount < 1) {
      throw new RangeError(
        `DraftStore needs room for at least one draft, and ` +
          `was given ${String(options.maximumDraftCount)}.`,
      );
    }
    this.#now = options.now ?? (() => Date.now());
    this.#maximumDraftCount = options.maximumDraftCount;
  }

  /** Never mistake eviction for the person clearing a line that is being saved. */
  public retain(draftKey: string, discard: () => void): () => void {
    this.#retained.set(draftKey, discard);
    return () => {
      if (this.#retained.get(draftKey) !== discard) return;
      this.#retained.delete(draftKey);
      this.#evictOldestBeyondCeiling();
    };
  }

  /** Only a session removed from the directory has no draft destination left. */
  public forgetSession(draftKey: string): void {
    this.#retained.get(draftKey)?.();
    this.clear(draftKey);
  }

  public read(draftKey: string): DraftEntry | undefined {
    return this.#draftsByKey.get(draftKey)?.entry;
  }

  /** A selection belongs to an exact edit, even when two drafts have identical words. */
  public selectionFor(entry: DraftEntry): DraftCaret | undefined {
    return this.#selections.get(entry);
  }

  public rememberSelection(entry: DraftEntry, caret: DraftCaret): void {
    this.#selections.set(entry, caret);
  }

  /** Move a selection with a draft or across an insertion or deletion of returned words. */
  public carrySelection(
    before: DraftEntry | undefined,
    after: DraftEntry | undefined,
    changed?: DraftEntry["replaced"],
  ): boolean {
    // A trailing newline already puts the person on the next line, even when it's empty.
    if (!before || !after || (changed && changed.start > before.text.length)) return false;
    const caret = this.selectionFor(before);
    const offset = after.text.length - before.text.length;
    // Both ends inside a withdrawn message collapse onto the cut, including its line break.
    const move = (position: number): number =>
      !changed || position < changed.start ? position : Math.max(position, changed.end) + offset;
    this.rememberSelection(after, {
      ...caret,
      selectionStart: move(caret?.selectionStart ?? before.text.length),
      selectionEnd: move(caret?.selectionEnd ?? before.text.length),
      textLength: after.text.length,
    });
    return true;
  }

  /** Only the exact line released after a successful save can be refilled from the daemon. */
  public markSaved(draftKey: string): void {
    const entry = this.read(draftKey);
    if (entry) this.#savedLines.add(entry);
  }

  /** A first press can precede the creation of the session it will belong to. */
  public get isSending(): boolean {
    for (const { values } of this.#draftsByKey.values()) {
      if (values && temporaryInput(values).isSending?.()) return true;
    }
    return false;
  }

  /** Session holders flush their retained lines. First messages and child steers live only here. */
  public hasTemporaryInput(): boolean {
    for (const [key, { entry, values }] of this.#draftsByKey) {
      if (entry && !this.#retained.has(key) && !this.#savedLines.has(entry)) return true;
      if (values && hasTemporaryChanges(values)) return true;
    }
    return false;
  }

  /** Allocate the picked view's in-memory state, shared by its controls and its composer. */
  public newSession(draftId: string): HeldValues {
    const existing = this.peekNewSession(draftId);
    if (existing !== undefined) {
      return existing;
    }
    const values = new HeldValues();
    this.#draftsByKey.set(draftId, { values, updatedAt: this.#now() });
    this.#evictOldestBeyondCeiling(draftId);
    return values;
  }

  /** A stale address cannot open another draft. */
  public peekNewSession(draftId: string): HeldValues | undefined {
    return this.#draftsByKey.get(draftId)?.values;
  }

  /** Drop the picked view once its message belongs to the new session. */
  public discardNewSession(draftId: string): void {
    if (this.#draftsByKey.delete(draftId)) {
      this.#notify(draftId);
    }
  }

  /** Set or clear the line while keeping the view's other picks. */
  public write(draftKey: string, text: string, replaced?: DraftEntry["replaced"]): void {
    if (text.length === 0) {
      this.clear(draftKey);
      return;
    }
    const updatedAt = this.#now();
    this.#draftsByKey.set(draftKey, {
      ...this.#draftsByKey.get(draftKey),
      entry: { draftKey, text, updatedAt, ...(replaced ? { replaced } : {}) },
      updatedAt,
    });
    this.#evictOldestBeyondCeiling(draftKey);
    this.#notify(draftKey);
  }

  public clear(draftKey: string): void {
    const held = this.#draftsByKey.get(draftKey);
    if (held?.entry === undefined) {
      return;
    }
    if (held.values === undefined) {
      this.#draftsByKey.delete(draftKey);
    } else {
      this.#draftsByKey.set(draftKey, { values: held.values, updatedAt: this.#now() });
    }
    this.#notify(draftKey);
  }

  /** Per-composer subscription, so typing in one composer re-renders only that one. */
  public subscribe(
    draftKey: string,
    listener: (draft: DraftEntry | undefined) => void,
  ): () => void {
    let listeners = this.#subscribersByKey.get(draftKey);
    if (listeners === undefined) {
      listeners = new Set();
      this.#subscribersByKey.set(draftKey, listeners);
    }
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
      if (listeners.size === 0) {
        this.#subscribersByKey.delete(draftKey);
      }
    };
  }

  /** Drop everything. The window is closing; nothing here outlives it anyway. */
  public dispose(): void {
    for (const discard of this.#retained.values()) discard();
    this.#draftsByKey.clear();
    this.#subscribersByKey.clear();
    this.#retained.clear();
  }

  // Retained drafts cannot be evicted. Count them separately so a late stream update during
  // an outage cannot evict a fresh pick simply because every older line is still saving.
  #evictOldestBeyondCeiling(inserted?: string): void {
    while (this.#draftsByKey.size > this.#maximumDraftCount) {
      let cached = 0;
      let oldestKey: string | undefined;
      let oldestUpdatedAt = Number.POSITIVE_INFINITY;
      for (const [key, entry] of this.#draftsByKey) {
        if (this.#retained.has(key)) continue;
        cached++;
        if (key !== inserted && entry.updatedAt < oldestUpdatedAt) {
          oldestUpdatedAt = entry.updatedAt;
          oldestKey = key;
        }
      }
      if (cached <= this.#maximumDraftCount || oldestKey === undefined) {
        return;
      }
      this.discardNewSession(oldestKey);
    }
  }

  #notify(draftKey: string): void {
    const listeners = this.#subscribersByKey.get(draftKey);
    if (listeners === undefined) {
      return;
    }
    const draft = this.read(draftKey);
    for (const listener of listeners) {
      listener(draft);
    }
  }
}

/** The composer and its session or new pick own the same pending input across views. */
export function temporaryInput(values: HeldValues): TemporaryInput {
  return values.valueOf(TEMPORARY_INPUT, () => ({ edits: [], recovery: new RecoverableEdits() }));
}

/** Read the original buffers in this view, even after a move unmounts the editors. */
export function temporaryWords(
  values: HeldValues,
  edit: DraftEdit | undefined,
  scope: UnsentScope,
): string[] {
  const { edits, draft, recovery } = temporaryInput(values);
  const words = edits.flatMap((read) => read());
  if (scope === "all") {
    for (const item of recovery.snapshot()) words.push(item.text);
  }
  const line = draft?.();
  if (line) words.push(line);
  const editedLine = edit?.hasChanges() && temporaryInput(edit.held).draft?.();
  if (editedLine) words.push(editedLine);
  return words.filter(Boolean);
}

/** Check unsaved input even after its pane or composer has been unmounted. */
export function hasTemporaryChanges(values: HeldValues, hasDraft?: () => boolean): boolean {
  const input = temporaryInput(values);
  return (
    input.recovery.snapshot().length > 0 ||
    input.edits.some((read) => read().length > 0) ||
    (input.hasChanges?.() ?? hasDraft?.() ?? false)
  );
}
