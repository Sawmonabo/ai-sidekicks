// The emulator's mount point: a DOM box and the lifetime of one `XtermTerminalAdapter` against it.
// The emulator's code arrives a commit after the mount (`loader.ts`), so the box reads
// `Loading…` after the short delay until it lands, and on until the shell's first frame where the
// pane awaits one, or `Couldn't load terminal` with `Retry`. The line stands over the emulator, so
// the grid keeps its size and fit while it shows; one line serves both waits, so the delay runs
// once. A box the pane hides keeps its emulator off screen, still written to, and puts it back as
// it stood when shown again; it builds none before it is first shown, so no grid is fitted to a
// box that has no size. This component names the region and leaves the live text to xterm's own
// `aria-live` region, since announcing the grid again would read every cell twice.

import "./XtermMountPoint.css";

import { useEffect, useLayoutEffect, useRef, useState } from "react";

import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { useChunkLoad } from "#renderer/hooks/useChunkLoad.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import type { Clock } from "#renderer/lib/clock.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { terminalEmulatorLoader, type TerminalEmulatorModule } from "../loader.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { TerminalRendererMode } from "../xterm/addons.js";
import type { TerminalGridSize, XtermTerminalAdapter } from "../xterm/adapter.js";

/** Props for the emulator's box: which terminal, the write gate, and the callbacks to forward. */
export interface XtermMountPointProps {
  /** The shell this emulator shows, by its terminal id. */
  readonly terminalId: string;
  /** Whether the lease says this user may type. Watch mode is `false`. */
  readonly isWriteEnabled: boolean;
  /** Whether the shell's first frame is yet to arrive, so the box reads `Loading…` meanwhile. */
  readonly isAwaitingOutput?: boolean | undefined;
  /**
   * Whether the box is on screen; absent is shown. Hidden, the emulator is taken off screen and
   * kept, with its output still written in, and nothing reads `Loading…`.
   */
  readonly isShown?: boolean | undefined;
  /** The terminal region's accessible name, supplied by the pane that mounted it. */
  readonly label: string;
  /** The window's clock, from `useClock()`, which delays the loading line. */
  readonly clock: Clock;
  /** Where keystrokes go. Absent means this terminal never writes to the wire. */
  readonly onKeystroke?: ((data: string) => void) | undefined;
  /** Where pasted text goes, whole. Absent leaves a paste to the keystroke path. */
  readonly onPaste?: ((text: string) => void) | undefined;
  /** Told the grid's columns and rows once it is fitted, and again each time a fit changes them. */
  readonly onGridResize?: ((size: TerminalGridSize) => void) | undefined;
  /** Where an allowed link goes. Absent means links render and never activate. */
  readonly onActivateLink?: ((url: string) => void) | undefined;
  /**
   * Told which renderer the instance settled on, and again on every change: a lost WebGL
   * context falls the instance back to the DOM renderer for good.
   */
  readonly onRendererMode?: ((mode: TerminalRendererMode) => void) | undefined;
  /**
   * Starts feeding the shell's output into the emulator once it is on screen, and returns what
   * stops it before the emulator goes. A new function opens the feed again on a new emulator, so
   * the parent keeps it stable for one shell.
   */
  readonly openOutput?: ((adapter: XtermTerminalAdapter) => Unsubscribe) | undefined;
}

/** The emulator's box for one terminal, with a region name that carries the write gate. */
export function XtermMountPoint(props: XtermMountPointProps): React.JSX.Element {
  // State, not a ref, so the emulator is built once the box first renders it, which it does only
  // while shown, and kept while hidden.
  const [mountElement, setMountElement] = useState<HTMLDivElement | null>(null);
  const adapterRef = useRef<XtermTerminalAdapterInstance | undefined>(undefined);
  const [rendererMode, setRendererMode] = useState<TerminalRendererMode | undefined>(undefined);
  const {
    state: emulator,
    retry: retryEmulator,
    attempt: emulatorAttempt,
  } = useChunkLoad(terminalEmulatorLoader, "terminal-emulator-chunk");

  const {
    terminalId,
    isShown = true,
    isWriteEnabled,
    onKeystroke,
    onPaste,
    onGridResize,
    onActivateLink,
    onRendererMode,
    openOutput,
  } = props;
  const callbacksRef = useLatestRef({
    onKeystroke,
    onPaste,
    onGridResize,
    onActivateLink,
    onRendererMode,
  });
  // Callbacks live in `callbacksRef`, so a parent's fresh function identities do not rebuild
  // the emulator and drop its scrollback. What the terminal can do is what rebuilds it: gaining
  // or losing a capability does, a fresh function for an existing one does not.
  const canWriteToWire = onKeystroke !== undefined;
  const canPaste = onPaste !== undefined;
  const canActivateLinks = onActivateLink !== undefined;
  // A terminal takes typing only while the lease allows it and a keystroke has somewhere to go.
  const isWritable = isWriteEnabled && canWriteToWire;
  // The lease as the mount effect sees it, so the write gate has one mutator: a replaced
  // adapter is built with this answer, and `setWriteEnabled` moves it only when the lease
  // moves. Applying the gate only from the lease effect left a fresh binding shut while the
  // box read `data-write-enabled="true"`.
  const isWritableRef = useLatestRef(isWritable);

  useEffect(() => {
    if (emulator.status !== "loaded" || mountElement === null) {
      // No mount element yet, so there is nothing to pair a disposal with.
      return undefined;
    }
    const adapter = new emulator.module.XtermTerminalAdapter({
      terminalId,
      isWriteEnabled: isWritableRef.current,
      onKeystroke: canWriteToWire
        ? (data: string): void => {
            callbacksRef.current.onKeystroke?.(data);
          }
        : undefined,
      onPaste: canPaste
        ? (text: string): void => {
            callbacksRef.current.onPaste?.(text);
          }
        : undefined,
      onActivateLink: canActivateLinks
        ? (url: string): void => {
            callbacksRef.current.onActivateLink?.(url);
          }
        : undefined,
    });
    adapterRef.current = adapter;
    let unsubscribeFromRendererMode: (() => void) | undefined;
    let unsubscribeFromGridSize: Unsubscribe | undefined;
    let closeOutput: Unsubscribe | undefined;
    // One guard around every step that can leave an emulator behind: React pairs a disposal
    // only with the cleanup this effect returns. `subscribeToRendererMode` delivers the mode
    // synchronously, so a throwing `onRendererMode` would escape before the cleanup existed
    // and leak the emulator and its renderer allocation. Dispose and re-raise.
    try {
      adapter.attach(mountElement);
      // After the attach, so the settled mode is reported once. Later deliveries are context
      // losses, which arrive asynchronously.
      unsubscribeFromRendererMode = adapter.subscribeToRendererMode((mode) => {
        setRendererMode(mode);
        callbacksRef.current.onRendererMode?.(mode);
      });
      unsubscribeFromGridSize = adapter.subscribeToGridSize((size) => {
        callbacksRef.current.onGridResize?.(size);
      });
      closeOutput = openOutput?.(adapter);
    } catch (setupFailure: unknown) {
      adapterRef.current = undefined;
      adapter.dispose();
      throw setupFailure;
    }
    return () => {
      adapterRef.current = undefined;
      // Before the disposal, so its mode reset is not delivered into a tree React is dropping.
      unsubscribeFromRendererMode?.();
      unsubscribeFromGridSize?.();
      // Before the disposal, so no frame is written into an emulator that is gone.
      closeOutput?.();
      // Final, not `detach()`: the pane is going away, so the renderer hold must go back.
      adapter.dispose();
    };
  }, [
    emulator,
    terminalId,
    canWriteToWire,
    canPaste,
    canActivateLinks,
    callbacksRef,
    isWritableRef,
    openOutput,
    mountElement,
  ]);

  // Hidden, the emulator leaves the box, so it neither fits to it nor takes a key or a paste; shown
  // again, it is put back and fitted. Rerun with the mount effect, so a rebuilt emulator is hidden
  // too.
  useEffect(() => {
    const adapter = adapterRef.current;
    if (isShown || adapter === undefined || mountElement === null) {
      return undefined;
    }
    adapter.detach();
    return () => {
      adapter.attach(mountElement);
    };
  }, [
    isShown,
    emulator,
    terminalId,
    canWriteToWire,
    canPaste,
    canActivateLinks,
    openOutput,
    mountElement,
  ]);

  // A text size step moves the type step the stylesheet sets the grid in, which the emulator
  // reads only on attach and when told.
  const rootFontSizePx = useRootFontSizePx();
  useEffect(() => {
    adapterRef.current?.followMountTypeface();
  }, [rootFontSizePx]);

  // Separate from the mount effect because the lease changes far more often than the pane
  // mounts. It watches the lease only and is the write gate's one mutator.
  useLayoutEffect(() => {
    adapterRef.current?.setWriteEnabled(isWritable);
  }, [isWritable]);

  return (
    <div
      className="meridian-terminal-mount-point"
      data-renderer={rendererMode ?? "pending"}
      data-write-enabled={isWritable ? "true" : "false"}
      hidden={!isShown}
    >
      {isShown &&
      (emulator.status === "loading" ||
        (emulator.status === "loaded" && props.isAwaitingOutput === true)) ? (
        <div className="meridian-terminal-mount-point__loading">
          <LoadingNotice clock={props.clock} placement="block" title="Loading…" />
        </div>
      ) : null}
      {emulator.status === "loaded" && (isShown || mountElement !== null) ? (
        <div
          className="meridian-terminal-mount-point__mount-element"
          ref={setMountElement}
          role="group"
          aria-label={isWritable ? props.label : `${props.label}, read-only`}
        />
      ) : emulator.status === "failed" && isShown ? (
        <Nothing
          kind="error"
          placement="block"
          title="Couldn't load terminal"
          action={<TryAgainButton word="Retry" onPress={retryEmulator} />}
          attempt={emulatorAttempt}
        />
      ) : null}
    </div>
  );
}

/** The adapter instance type, taken from the class the loader resolves. */
type XtermTerminalAdapterInstance = InstanceType<TerminalEmulatorModule["XtermTerminalAdapter"]>;
