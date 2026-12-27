// The app's wrapper over `@xterm/xterm`: one terminal, composed from `addons.ts`
// (addons and renderer choice), `links.ts` (both link paths, through `link-guard.ts`),
// `mount-binding.ts` (size seam and write gate) and `queries.ts` (the questions it never answers).
//
// This class owns the emulator's life: built on first attach, kept across a detach, disposed
// once. It never decides who may write; the pane hands it the lease's answer.
// `allowProposedApi` is set here because only the `unicode` getter needs it; the addon that
// uses it loads in `addons.ts`.

// The library's sheet is imported here so it rides the lazy emulator chunk
// (`loader.ts`) with the code that draws the grid.
import "@xterm/xterm/css/xterm.css";

import { Terminal, type ITerminalOptions, type ITheme } from "@xterm/xterm";

import type { TerminalCellSize } from "@ai-sidekicks/contracts/terminal";
import type { SelectionEnd } from "#renderer/components/SendToDraft/SendToDraft.js";
import type { FindStepDirection } from "#renderer/lib/find.js";
import type { TerminalScroll } from "#renderer/registries/commands/terminal.js";
import { TERMINAL_DEFAULT_SCROLLBACK_LINES } from "../../caps.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { TerminalRendererPool, terminalRendererPool } from "../renderer-pool.js";
import { TerminalAddonSuite, type TerminalRendererMode } from "./addons.js";
import { XtermMountBinding } from "./mount-binding.js";
import { ignoreTerminalQueries } from "./queries.js";
import { buildTerminalLinkHandler, buildTerminalWebLinksAddon } from "./links.js";
import { applyDeclaredMonospaceTypeface } from "./typeface.js";

/** A grid's size in character cells. */
export interface TerminalGridSize {
  readonly columns: number;
  readonly rows: number;
}

/** What one adapter is built with: its terminal id, renderer pool, and callbacks. */
export interface XtermTerminalAdapterOptions {
  /** The shell this adapter is a view of, by its terminal id. */
  readonly terminalId: string;
  readonly pool?: TerminalRendererPool | undefined;
  /**
   * Whether the lease already says this user may type, at build time; absent means shut. A
   * construction input, because a binding corrected afterwards is briefly wrong.
   */
  readonly isWriteEnabled?: boolean | undefined;
  /** Where a user's keystrokes go. Absent means this terminal never writes. */
  readonly onKeystroke?: ((data: string) => void) | undefined;
  /** Where pasted text goes, whole. Absent leaves a paste to the library, as typed keys. */
  readonly onPaste?: ((text: string) => void) | undefined;
  /** Where an allowed link goes. Absent means links render and never activate. */
  readonly onActivateLink?: ((url: string) => void) | undefined;
}

/**
 * One terminal: the emulator, its addons, its renderer, its teardown.
 *
 * Constructed outside a render body and disposed by whoever constructed it. The
 * emulator survives `detach()`, so a pane that moves keeps its scrollback and its
 * renderer; only `dispose()` is final.
 */
export class XtermTerminalAdapter {
  readonly #onActivateLink: ((url: string) => void) | undefined;
  readonly #addons: TerminalAddonSuite;
  readonly #mountBinding: XtermMountBinding;
  readonly #gridSizeChanges = new Emitter<TerminalGridSize>("terminal grid size");
  /** The size the last fit settled on, `undefined` before the first. */
  #gridSize: TerminalGridSize | undefined;
  // Built on the first attach and dropped with the adapter, so no reference to a disposed
  // emulator and its buffer outlives it.
  #terminal: Terminal | undefined;
  #isDisposed = false;
  #historyPosition: number | undefined;

  /** History controls never send bytes to the process. */
  public readonly scroll: TerminalScroll = {
    pageUp: () => this.#terminal?.scrollPages(-1),
    pageDown: () => this.#terminal?.scrollPages(1),
    lineUp: () => this.#terminal?.scrollLines(-1),
    lineDown: () => this.#terminal?.scrollLines(1),
    toTop: () => this.#terminal?.scrollToTop(),
    toBottom: () => this.#terminal?.scrollToBottom(),
  };

  public constructor(options: XtermTerminalAdapterOptions) {
    this.#onActivateLink = options.onActivateLink;
    this.#addons = new TerminalAddonSuite(options.terminalId, options.pool ?? terminalRendererPool);
    this.#mountBinding = new XtermMountBinding({
      isWriteEnabled: options.isWriteEnabled,
      onKeystroke: options.onKeystroke,
      onPaste: options.onPaste,
      onMountResize: () => {
        this.fitToMountPoint();
      },
    });
  }

  /** The renderer this instance is on now. */
  public get rendererMode(): TerminalRendererMode {
    return this.#addons.rendererMode;
  }

  /**
   * Be told which renderer this instance is on, now and whenever that changes. The caller
   * unsubscribes; disposal drops every sink regardless.
   */
  public subscribeToRendererMode(sink: (mode: TerminalRendererMode) => void): Unsubscribe {
    return this.#addons.subscribeToRendererMode(sink);
  }

  /**
   * Be told the grid's size each time a fit changes it, and now if one has settled. A scrollback
   * redraw's passing size is never told: only the fit after it is.
   */
  public subscribeToGridSize(sink: (size: TerminalGridSize) => void): Unsubscribe {
    if (this.#gridSize !== undefined) {
      sink(this.#gridSize);
    }
    return this.#gridSizeChanges.subscribe(sink);
  }

  /** Whether an emulator exists yet. False before the first attach and after disposal. */
  public get isEmulatorLive(): boolean {
    return this.#terminal !== undefined;
  }

  /** Lines the buffer is holding, scrollback included. Bounded by the scrollback. */
  public get bufferLineCount(): number {
    return this.#terminal?.buffer.active.length ?? 0;
  }

  /**
   * Put the emulator on screen: built on first call and reused after, so a remount does not
   * mint a second WebGL context. A second mount element moves the emulator.
   *
   * The move is done here because in `@xterm/xterm` 6.0.0 (measured in the shipped bundle)
   * `Terminal.open()` builds and appends the element only on its first call; later calls just
   * re-point the library's window reference. The re-append below moves the grid.
   */
  public attach(mountElement: HTMLElement): void {
    if (this.#isDisposed) {
      return;
    }
    const terminal = this.#terminal ?? this.#buildTerminal();
    // So a remount onto an element whose declared face or size moved follows it.
    applyDeclaredMonospaceTypeface(terminal, mountElement);
    const builtElement = terminal.element;
    if (builtElement !== undefined) {
      mountElement.append(builtElement);
    }
    terminal.open(mountElement);
    this.#addons.selectRendererFor(terminal);
    this.#mountBinding.showOn(mountElement);
    this.fitToMountPoint();
  }

  /**
   * Take the emulator off screen and keep it, with its scrollback and renderer. The element
   * is removed too: dropping only the tie would leave xterm's element painted and
   * interactive beside the one the pane moved to, and a person could type into the ghost.
   */
  public detach(): void {
    this.#terminal?.element?.remove();
    this.#mountBinding.detach();
  }

  /** Put the typing cursor in the emulator, once it is on screen. */
  public focus(): void {
    this.#terminal?.focus();
  }

  /** Say whether this user may type. The answer is the lease's, handed down. */
  public setWriteEnabled(isWriteEnabled: boolean): void {
    this.#mountBinding.setWriteEnabled(isWriteEnabled);
  }

  /** Whether a keystroke may reach the wire now: the lease allows it and a mount point holds it. */
  public get isWriteEnabled(): boolean {
    return this.#mountBinding.isWriteEnabled;
  }

  /** The running program chooses the escape sequence for unmodified cursor keys. */
  public get usesApplicationCursorKeys(): boolean {
    return this.#terminal?.modes.applicationCursorKeysMode ?? false;
  }

  /** The library's own gate, read back rather than mirrored. */
  public get isStdinDisabled(): boolean | undefined {
    return this.#mountBinding.isStdinDisabled;
  }

  /**
   * Write the shell's output bytes into the buffer, as the daemon sent them. The only way output
   * reaches the screen; the emulator decodes UTF-8 itself, so a character split across two chunks
   * is joined.
   */
  public write(chunk: Uint8Array, onWritten?: (() => void) | undefined): void {
    this.#terminal?.write(chunk, onWritten);
  }

  /**
   * Draw a scrollback window afresh: clear the screen and its history, size the grid to the
   * columns and rows the window was last drawn at so a program's boxes come back unwrapped, write
   * the window, then fit the grid back to its mount element. The clear and the resize take effect
   * at once rather than in write order, so call it only once every earlier write has been parsed.
   */
  public redrawScrollback(
    window: { readonly data: Uint8Array; readonly columns: number; readonly rows: number },
    onDrawn?: (() => void) | undefined,
  ): void {
    const terminal = this.#terminal;
    if (terminal === undefined) {
      return;
    }
    terminal.reset();
    terminal.resize(window.columns, window.rows);
    terminal.write(window.data, () => {
      this.fitToMountPoint();
      if (this.#historyPosition !== undefined && !this.#isDisposed) {
        terminal.scrollToLine(Math.max(0, terminal.buffer.active.baseY - this.#historyPosition));
        this.#historyPosition = undefined;
      }
      onDrawn?.();
    });
  }

  /**
   * Re-measure the grid against its mount element; the observer drives it, no timer. Skipped
   * before the emulator is built or while detached, when there is no grid or no box.
   */
  public fitToMountPoint(): void {
    const terminal = this.#terminal;
    if (terminal === undefined || this.#mountBinding.mountElement === undefined) {
      return;
    }
    this.#addons.fitGrid();
    const { cols: columns, rows } = terminal;
    const previous = this.#gridSize;
    if (previous === undefined || previous.columns !== columns || previous.rows !== rows) {
      this.#gridSize = { columns, rows };
      this.#gridSizeChanges.emit(this.#gridSize);
    }
  }

  /**
   * Re-read the face and size the mount element declares and re-fit the grid to them. A text size
   * step calls it: the step changes the type, and the mount element's box may not move with it.
   */
  public followMountTypeface(): void {
    const mountElement = this.#mountBinding.mountElement;
    if (this.#terminal === undefined || mountElement === undefined) {
      return;
    }
    applyDeclaredMonospaceTypeface(this.#terminal, mountElement);
    this.fitToMountPoint();
  }

  /** The visible grid, as text, through the serialize addon. */
  public serialize(): string {
    return this.#addons.serialize();
  }

  /** Distance from the live bottom, in rows. A following reader stays on the latest line. */
  public get historyPosition(): number {
    const buffer = this.#terminal?.buffer.active;
    return this.#historyPosition ?? (buffer ? buffer.baseY - buffer.viewportY : 0);
  }

  /** Restore a returning reader once the first replay is drawn at its actual size. */
  public restoreHistoryPosition(position: number | undefined): void {
    this.#historyPosition = position;
  }

  /** Empty the local history without changing the running program. */
  public clear(): void {
    this.#terminal?.clearSelection();
    this.#terminal?.clear();
  }

  /** Apply an appearance change to the running emulator. */
  public applyTheme(theme: ITheme): void {
    this.#mountBinding.applyTheme(theme);
  }

  /** Measure the painted screen rather than the padding around the grid. */
  public get cellSize(): TerminalCellSize | undefined {
    const terminal = this.#terminal;
    const screen = terminal?.element?.querySelector(".xterm-screen")?.getBoundingClientRect();
    if (!terminal || !screen?.width || !screen.height) return undefined;
    const width = Math.round(screen.width / terminal.cols);
    const height = Math.round(screen.height / terminal.rows);
    return width > 0 && height > 0 ? { width, height } : undefined;
  }

  /** The text of a selection, which may span wrapped rows in the scrollback. */
  public get selection(): string {
    return this.#terminal?.getSelection() ?? "";
  }

  /** Follow the selection's end in viewport coordinates, including as the history scrolls. */
  public watchSelection(update: (end: SelectionEnd | undefined) => void): Unsubscribe {
    const terminal = this.#terminal;
    if (!terminal) return () => undefined;
    const place = (): void => {
      const end = terminal.getSelectionPosition()?.end;
      const screen =
        end && terminal.element?.querySelector(".xterm-screen")?.getBoundingClientRect();
      if (!end || !screen?.width || !screen.height) {
        update(undefined);
        return;
      }
      const row = end.y - terminal.buffer.active.viewportY;
      update({
        x: screen.left + (end.x / terminal.cols) * screen.width,
        y: screen.top + ((row + 1) / terminal.rows) * screen.height,
      });
    };
    const subscriptions = [
      terminal.onSelectionChange(place),
      terminal.onScroll(() => {
        if (terminal.hasSelection()) place();
      }),
      terminal.onResize(place),
    ];
    place();
    return () => subscriptions.forEach((subscription) => subscription.dispose());
  }

  /** Draw matches with the current terminal palette and advance the active one. */
  public findNext(
    query: string,
    direction: FindStepDirection = "next",
    incremental = false,
  ): boolean {
    const search = this.#addons.search;
    const theme = this.#terminal?.options.theme;
    if (!search || !theme?.yellow || !theme.cyan || !query) return false;
    const options = {
      incremental,
      decorations: {
        matchBorder: theme.yellow,
        matchOverviewRuler: theme.yellow,
        activeMatchBorder: theme.cyan,
        activeMatchColorOverviewRuler: theme.cyan,
      },
    };
    return direction === "previous"
      ? search.findPrevious(query, options)
      : search.findNext(query, options);
  }

  /** Watch the search addon's match count and its zero-based current index. */
  public watchMatches(
    update: (result: { resultIndex: number; resultCount: number }) => void,
  ): Unsubscribe {
    const subscription = this.#addons.search?.onDidChangeResults(update);
    return () => subscription?.dispose();
  }

  /** Release only the find marks and its selection. */
  public clearFind(): void {
    this.#addons.search?.clearDecorations();
    this.#terminal?.clearSelection();
  }

  /**
   * Final. Releases the renderer-mode sinks, this terminal's hold on its renderer, the mount
   * tie and the emulator, in that order. The addons' disposal runs inside the terminal's, so
   * the order is composed here, the only place that knows when the emulator goes.
   */
  public dispose(): void {
    if (this.#isDisposed) {
      return;
    }
    this.#isDisposed = true;
    this.#gridSizeChanges.clear();
    this.#addons.releaseBeforeEmulatorDisposal();
    this.#mountBinding.dispose();
    this.#terminal?.dispose();
    this.#terminal = undefined;
    this.#addons.dropAfterEmulatorDisposal();
  }

  #buildTerminal(): Terminal {
    const options: ITerminalOptions = {
      scrollback: TERMINAL_DEFAULT_SCROLLBACK_LINES,
      cursorBlink: false,
      cursorStyle: "block",
      cursorInactiveStyle: "outline",
      // The only proposed API this wrapper uses is the `unicode` getter.
      allowProposedApi: true,
      // The only textual output: the grid is a canvas under WebGL and positioned spans under
      // DOM. xterm builds its accessible row list and live region only under this option, and
      // `XtermMountPoint.tsx` names the region without announcing anything itself.
      screenReaderMode: true,
      // The bytes are the PTY's own, which already end a line with CR LF; a bare LF is a cursor
      // move a full-screen program relies on, so no line ending is rewritten.
      convertEol: false,
      // A row exactly as tall as the face, which the library rounds up to whole device pixels at
      // every size and density, so rows abut. Past 1 the cell grows and a glyph the font draws is
      // centered in it, leaving a band of ground between one row's block glyphs and the next's.
      lineHeight: 1,
      // Block and box glyphs drawn as shapes filling the cell rather than from the font, whose
      // block glyph stops short of the row and leaves a seam.
      customGlyphs: true,
      linkHandler: buildTerminalLinkHandler(this.#onActivateLink),
    };
    const terminal = new Terminal(options);
    ignoreTerminalQueries(terminal);
    this.#addons.loadInto(terminal);
    if (this.#onActivateLink !== undefined) {
      // Gated on the sink: without one, printed URLs would be underlined and their clicks
      // swallowed.
      terminal.loadAddon(buildTerminalWebLinksAddon(this.#onActivateLink));
    }
    this.#mountBinding.bindEmulator(terminal);
    this.#terminal = terminal;
    return terminal;
  }
}
