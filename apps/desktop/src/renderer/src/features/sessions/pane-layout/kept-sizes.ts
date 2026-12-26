// Pane and file column widths and the stacked terminal's height as a person last set them, kept for
// this install: a width dragged in one session is the width that pane opens at in every other,
// and after a restart. One durable record in the global partition under the `layout` class,
// written when an edge is released. A failed read opens panes at their default widths and
// keeps the refusal for the session screen.

import {
  recordRefusedMemberPaths,
  type RefusedMemberIssues,
} from "#renderer/lib/diagnostic-capture/refused-member-record.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import { isPaneKind, type BlockPaneKind } from "#renderer/routing/panes/kinds.js";
import { DurableViewState } from "#renderer/store/persistence/durable-view-state.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import type { Unsubscribe } from "#shared/preload-api.js";

/** The record key inside the global partition. Identifier-shaped, as the store requires. */
const KEPT_PANE_SIZES_KEY = "pane-sizes";

/** The member a kind's width is kept under. */
const WIDTH_MEMBER = "widthPx";

/** The width set inside Review, independent of the width of the pane. */
const FILE_COLUMN_MEMBER = "fileColumnWidthPx";

/** The member the stacked terminal's height is kept under, beside the terminal's width. */
const STACKED_HEIGHT_MEMBER = "stackedHeightPx";

/** The sizes a pane layout draws from, read off the kept record. */
export interface PaneSizes {
  /** Each kind's width a person set, in CSS px; absent at its opening width. */
  readonly widthsPx: Readonly<Partial<Record<BlockPaneKind, number>>>;
  /** The changed-file column's width, absent at its measured width. */
  readonly fileColumnWidthPx?: number;
  /** The stacked terminal's height a person set, in CSS px; `undefined` at its third. */
  readonly terminalHeightPx: number | undefined;
}

/** The kept record: each pane kind's sizes, in CSS px, only those a person set. */
type KeptPaneSizesRecord = Readonly<Record<string, Readonly<Record<string, number>>>>;

interface SizeChange {
  readonly kind: BlockPaneKind;
  readonly member: string;
  readonly sizePx: number | undefined;
}

/** The sizes before any was set or read: every pane at its opening size. */
const NO_KEPT_SIZES: KeptPaneSizesRecord = {};

/** The kept pane sizes for this install, durable. One per durable store. */
export class KeptPaneSizes {
  readonly #state: DurableViewState<KeptPaneSizesRecord>;
  readonly #changes = new Emitter<void>("kept pane sizes");
  // At most one pending change per size, including an explicit reset to its default.
  readonly #pending = new Map<string, SizeChange>();
  #hydration: Promise<void> | undefined;
  #isHydrated = false;
  #draft = NO_KEPT_SIZES;
  #sizesOf: { readonly record: KeptPaneSizesRecord; readonly sizes: PaneSizes } | undefined;

  public constructor(store: UiStateStore) {
    this.#state = new DurableViewState<KeptPaneSizesRecord>({
      store,
      key: KEPT_PANE_SIZES_KEY,
      valueClass: "layout",
      initial: NO_KEPT_SIZES,
      narrow: narrowKeptPaneSizes,
    });
    this.#state.subscribe(() => {
      if (this.#isHydrated) this.#changes.emit();
    });
  }

  /** The sizes now: the same object until the record changes, for `useSyncExternalStore`. */
  public get sizes(): PaneSizes {
    const record = this.#isHydrated ? this.#state.value : this.#draft;
    if (this.#sizesOf?.record !== record) {
      this.#sizesOf = { record, sizes: sizesOf(record) };
    }
    return this.#sizesOf.sizes;
  }

  /** The last refusal: a read that failed, or the last write the store refused. */
  public get lastRefusal(): Refusal | undefined {
    return this.#state.lastRefusal;
  }

  /** Be told when the sizes or the last refusal change. */
  public subscribe(sink: () => void): Unsubscribe {
    return this.#changes.subscribe(sink);
  }

  /** Reads the kept record once; a size set before it lands is not overwritten. */
  public hydrate(): Promise<void> {
    this.#hydration ??= this.#read();
    return this.#hydration;
  }

  /** Released when the durable store is replaced. Terminal. */
  public dispose(): void {
    this.#pending.clear();
    this.#changes.clear();
    this.#state.dispose();
  }

  /** Keeps one kind's width in CSS px, or returns it to its opening width with `undefined`. */
  public setPaneWidth(kind: BlockPaneKind, widthPx: number | undefined): void {
    this.#setMember(kind, WIDTH_MEMBER, widthPx);
  }

  /** Keeps the changed-file column width or restores its measured width. */
  public setFileColumnWidth(widthPx: number | undefined): void {
    this.#setMember("diff", FILE_COLUMN_MEMBER, widthPx);
  }

  /** Keeps the stacked terminal's height in CSS px, or returns it to a third with `undefined`. */
  public setTerminalHeight(heightPx: number | undefined): void {
    this.#setMember("terminal", STACKED_HEIGHT_MEMBER, heightPx);
  }

  async #read(): Promise<void> {
    await this.#state.hydrate();
    let record = this.#state.value;
    for (const change of this.#pending.values()) record = withSize(record, change);
    this.#pending.clear();
    this.#isHydrated = true;
    // Publish only the merged record, so no pane briefly reverts to the saved size.
    if (record === this.#state.value) this.#changes.emit();
    else await this.#state.commit(record);
  }

  #setMember(kind: BlockPaneKind, member: string, sizePx: number | undefined): void {
    const change = { kind, member, sizePx };
    if (!this.#isHydrated) {
      if (this.#pending.size === 0) void pendingSaves.writing(this.hydrate());
      this.#pending.set(kind + "." + member, change);
      this.#draft = withSize(this.#draft, change);
      this.#changes.emit();
      return;
    }
    const record = this.#state.value;
    const next = withSize(record, change);
    if (next !== record) void this.#state.commit(next);
  }
}

function withSize(
  record: KeptPaneSizesRecord,
  { kind, member, sizePx }: SizeChange,
): KeptPaneSizesRecord {
  if (record[kind]?.[member] === sizePx) return record;
  const sizes: Record<string, number> = { ...record[kind] };
  if (sizePx === undefined) delete sizes[member];
  else sizes[member] = sizePx;
  const next: Record<string, Readonly<Record<string, number>>> = { ...record };
  if (Object.keys(sizes).length === 0) delete next[kind];
  else next[kind] = sizes;
  return next;
}

/** The sizes a record holds, read by kind. */
function sizesOf(record: KeptPaneSizesRecord): PaneSizes {
  const widthsPx: Partial<Record<BlockPaneKind, number>> = {};
  for (const [kind, kindSizes] of Object.entries(record)) {
    const widthPx = kindSizes[WIDTH_MEMBER];
    if (isPaneKind(kind) && kind !== "transcript" && widthPx !== undefined) {
      widthsPx[kind] = widthPx;
    }
  }
  const fileColumnWidthPx = record["diff"]?.[FILE_COLUMN_MEMBER];
  return {
    widthsPx,
    terminalHeightPx: record["terminal"]?.[STACKED_HEIGHT_MEMBER],
    ...(fileColumnWidthPx === undefined ? {} : { fileColumnWidthPx }),
  };
}

/**
 * A kept record narrowed to what this build draws: a block pane kind's positive, finite sizes
 * under the members it keeps. A member past that is set aside alone, the sizes beside it kept,
 * and each one set aside is recorded in the window's diagnostics by its path.
 */
function narrowKeptPaneSizes(raw: unknown): KeptPaneSizesRecord | undefined {
  if (!isWireRecord(raw)) {
    recordSetAsideSizes([{ path: [] }]);
    return undefined;
  }
  const record: Record<string, Readonly<Record<string, number>>> = {};
  const setAside: { readonly path: readonly string[] }[] = [];
  for (const [kind, kindSizes] of Object.entries(raw)) {
    if (!isPaneKind(kind) || kind === "transcript" || !isWireRecord(kindSizes)) {
      setAside.push({ path: [kind] });
      continue;
    }
    const sizes: Record<string, number> = {};
    for (const [member, sizePx] of Object.entries(kindSizes)) {
      const isKeptMember =
        member === WIDTH_MEMBER ||
        (kind === "diff" && member === FILE_COLUMN_MEMBER) ||
        (kind === "terminal" && member === STACKED_HEIGHT_MEMBER);
      if (!isKeptMember || typeof sizePx !== "number" || !Number.isFinite(sizePx) || sizePx <= 0) {
        setAside.push({ path: [kind, member] });
        continue;
      }
      sizes[member] = sizePx;
    }
    if (Object.keys(sizes).length > 0) {
      record[kind] = sizes;
    }
  }
  if (setAside.length > 0) {
    recordSetAsideSizes(setAside);
  }
  return record;
}

function recordSetAsideSizes(issues: RefusedMemberIssues): void {
  recordRefusedMemberPaths({
    source: "features/sessions/pane-layout",
    kind: "kept-pane-size-set-aside",
    subject: "A kept pane size this build cannot draw was set aside",
    issues,
  });
}
