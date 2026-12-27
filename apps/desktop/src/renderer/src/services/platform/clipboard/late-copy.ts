// A copy whose content comes after it was asked for, as a long selection's text read in slices
// or a picture's encoding does, or whose content is ready but too long for one message: a long
// text, or any picture. Main reads what the clipboard holds when the copy is asked for, and the
// content is written only while the clipboard still holds that, so a copy made meanwhile, in this
// app or another, stands. The content's text and formatted flavor, or its picture's bytes, go to
// main a few pieces a slice before the write that names them, so no message, and no task on the
// page, grows with the content; main holds one copy's pieces for each clipboard, and a copy that
// settles lets its pieces go. Until a system-clipboard copy has written, given up or failed it is
// held in the bridge's pending copies, which a paste in this app waits for.

import { queueTaskIn } from "#renderer/lib/queued-task.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { piecedTextOf, TEXT_PIECE_LENGTH, type PiecedText } from "#renderer/lib/text/pieces.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { startSlice } from "#renderer/lib/work-slices.js";
import type {
  ClipboardContent,
  ClipboardPiece,
  PictureClipboardContent,
  TextClipboardContent,
} from "#shared/preload-api.js";
import type { PlatformBridge } from "../bridge.js";
import type { PendingCopyOutcome } from "./pending-copies.js";

/** A copy's text and any formatted flavor, each held in pieces. */
export interface PiecedTextClipboardContent {
  readonly text: PiecedText;
  readonly html?: PiecedText;
}

/** What a late copy writes: its text and any formatted flavor in pieces, or a picture. */
export type PiecedClipboardContent = PiecedTextClipboardContent | PictureClipboardContent;

/** Writes a late copy's content in one write: whether it was written. */
export type LateClipboardWrite = (content: PiecedClipboardContent) => Promise<boolean>;

/**
 * Adds `html` beside the text a late copy wrote, in one write, while the system clipboard still
 * holds that text: whether it was added.
 */
export type LateClipboardFormatting = (html: PiecedText) => Promise<boolean>;

/**
 * Content ready when its copy is asked for: a picture, or text and any formatted flavor, whole or
 * in pieces.
 */
export type ReadyClipboardContent = ClipboardContent | PiecedClipboardContent;

/**
 * Starts a copy now whose content `build` writes later through the write it is handed, which
 * lands only while no newer copy took the clipboard, and whose formatted flavor it may add after
 * its text through the second function; settles as `build` does, and asks main to let the copy's
 * pieces go, recording a refusal of that. Pieces are sent a few a slice in `view`. A copy to the
 * system clipboard is pending until its first write settles or `build` settles, whichever comes
 * first. A refused read of the clipboard rejects that write.
 */
export async function copyOnceBuilt<Result>(
  bridge: PlatformBridge,
  view: Window,
  build: (write: LateClipboardWrite, addFormatting: LateClipboardFormatting) => Promise<Result>,
  clipboard?: "selection",
  signal?: AbortSignal,
  onReplaced?: () => void,
): Promise<Result> {
  signal?.throwIfAborted();
  const copyId = crypto.randomUUID();
  const host = bridge.native;
  const snapshot =
    "takeClipboardSnapshot" in host ? host.takeClipboardSnapshot(copyId, clipboard) : undefined;
  // A refused read rejects the write that awaits it; a copy that writes nothing waits on none.
  snapshot?.catch(() => undefined);
  let endPending = (_outcome: PendingCopyOutcome): void => undefined;
  let stopObserving: (() => void) | undefined;
  let stopHolding: (() => void) | undefined;
  const drop = (beforeWrite?: true): void => {
    if ("copyContent" in host) {
      if (beforeWrite) release();
      return;
    }
    host.dropClipboardPieces(copyId, beforeWrite).catch((failure: unknown) => {
      recordRejectedRequest(LATE_COPY_SOURCE, "clipboard-pieces-not-dropped", failure);
    });
  };
  let released = false;
  const release = (): void => {
    if (released) return;
    released = true;
    stopObserving?.();
    stopHolding?.();
    endPending("failed");
    drop();
  };
  if (clipboard === undefined) {
    stopHolding = bridge.pendingClipboardCopies.hold(
      new Promise((resolve) => {
        endPending = resolve;
      }),
      () => {
        onReplaced?.();
        release();
      },
    );
    // The source window can close independently of the hidden bridge document.
    const leave = (): void => {
      onReplaced?.();
      release();
    };
    view.addEventListener?.("pagehide", leave);
    const system = view.navigator?.clipboard;
    const changed = (event: Event): void => {
      if (event.isTrusted) drop(true);
    };
    let listening = false;
    stopObserving = () => {
      view.removeEventListener?.("pagehide", leave);
      if (listening) system?.removeEventListener("clipboardchange", changed);
      stopObserving = undefined;
    };
    // Register only after main has finished every preceding write and sampled the result.
    // A notification about the preceding write must not cancel the next pending copy.
    if (system && !snapshot) {
      system.addEventListener("clipboardchange", changed);
      listening = true;
    } else if (snapshot && system && view.navigator.userActivation?.hasBeenActive) {
      void snapshot.then(
        () => {
          if (!stopObserving) return;
          system.addEventListener("clipboardchange", changed);
          listening = true;
        },
        () => undefined,
      );
    }
  }
  signal?.addEventListener("abort", release, { once: true });
  // Every piece names its clipboard, so main holds it beside the other clipboard's copy.
  const naming = clipboard === undefined ? { copyId } : { copyId, clipboard };
  const send = (flavor: "text" | "html", text: PiecedText): Promise<boolean> => {
    // Send even an empty text so main can distinguish it from a missing piece.
    const pieces = text.pieces.length === 0 ? [""] : text.pieces;
    return sendPieces(bridge, view, signal, pieces, (piece, index) => ({
      ...naming,
      flavor,
      index,
      piece,
    }));
  };
  const sendPicture = (png: Uint8Array<ArrayBuffer>): Promise<boolean> => {
    const starts = Array.from(
      { length: Math.max(1, Math.ceil(png.length / PICTURE_PIECE_BYTES)) },
      (_unused, index) => index * PICTURE_PIECE_BYTES,
    );
    // Each piece its own copy of its bytes: a view into the picture would send all of them.
    return sendPieces(bridge, view, signal, starts, (start, index) => ({
      ...naming,
      flavor: "png",
      index,
      piece: png.slice(start, start + PICTURE_PIECE_BYTES),
    }));
  };
  const write: LateClipboardWrite = async (content) => {
    try {
      if ("copyContent" in host) {
        if (released || clipboard || isReadAbandoned(signal)) return false;
        const whole = wholeContentOf(content);
        stopObserving?.();
        await host.copyContent(whole);
        endPending(whole);
        return true;
      }
      if (!snapshot) return false;
      const since = await snapshot;
      const sent =
        "png" in content
          ? await sendPicture(content.png)
          : (await send("text", content.text)) &&
            (content.html === undefined || (await send("html", content.html)));
      const isWritten =
        sent &&
        !isReadAbandoned(signal) &&
        (await host.copyToClipboardUnlessChanged(copyId, since));
      stopObserving?.();
      endPending(isWritten ? wholeContentOf(content) : "failed");
      return isWritten;
    } catch (failure: unknown) {
      endPending("failed");
      throw failure;
    }
  };
  const addFormatting: LateClipboardFormatting = async (html) => {
    // A browser cannot conditionally replace an earlier copy. Keep its original flavors.
    if (!("addClipboardFormatting" in host)) return false;
    return (
      (await send("html", html)) &&
      !isReadAbandoned(signal) &&
      (await host.addClipboardFormatting(copyId))
    );
  };
  try {
    const result = await build(write, addFormatting);
    endPending("given-up");
    return result;
  } catch (failure: unknown) {
    endPending("failed");
    throw failure;
  } finally {
    signal?.removeEventListener("abort", release);
    release();
  }
}

/**
 * Puts content ready now on the system clipboard: text whose flavors together fit one piece, as
 * one message; a picture, or longer text, sent in pieces a few a slice in `view` and written as a
 * late copy's is, so no message, and no task on the page, grows with the content, and a paste in
 * this app waits for it. Resolves whether it was written: `false` once a newer copy took the
 * clipboard while the pieces were sent. Rejects when main refuses a piece or the write.
 */
export async function copyReadyContent(
  bridge: PlatformBridge,
  view: Window,
  content: ReadyClipboardContent,
  signal?: AbortSignal,
  onReplaced?: () => void,
): Promise<boolean> {
  if (isReadAbandoned(signal)) return false;
  if ("png" in content) {
    return await copyOnceBuilt(
      bridge,
      view,
      (write) => write(content),
      undefined,
      signal,
      onReplaced,
    );
  }
  const text = wholeTextOf(content.text);
  const html = content.html === undefined ? undefined : wholeTextOf(content.html);
  if (text.length + (html?.length ?? 0) <= TEXT_PIECE_LENGTH) {
    await copyShortText(bridge, html === undefined ? { text } : { text, html }, onReplaced);
    return true;
  }
  const pieced: PiecedTextClipboardContent =
    content.html === undefined
      ? { text: piecedOf(content.text) }
      : { text: piecedOf(content.text), html: piecedOf(content.html) };
  return await copyOnceBuilt(bridge, view, (write) => write(pieced), undefined, signal, onReplaced);
}

/** Text that fits one message still owns pending pastes until the native write settles. */
export async function copyShortText(
  bridge: PlatformBridge,
  content: TextClipboardContent,
  onReplaced?: () => void,
): Promise<void> {
  const writing = bridge.native.copyToClipboard(content);
  const stopHolding = bridge.pendingClipboardCopies.hold(
    writing.then(
      (): PendingCopyOutcome => content,
      (): PendingCopyOutcome => "failed",
    ),
    onReplaced,
  );
  try {
    await writing;
  } finally {
    stopHolding();
  }
}

function wholeContentOf(content: PiecedClipboardContent): ClipboardContent {
  if ("png" in content) return content;
  const text = content.text.text;
  return content.html === undefined ? { text } : { text, html: content.html.text };
}

function wholeTextOf(text: string | PiecedText): string {
  return typeof text === "string" ? text : text.text;
}

function piecedOf(text: string | PiecedText): PiecedText {
  return typeof text === "string" ? piecedTextOf(text) : text;
}

/** Where a late copy's records in the window's diagnostics come from. */
const LATE_COPY_SOURCE = "services/platform/clipboard";

/**
 * The most bytes of a picture one piece carries: a few of them a slice keep the page's task, and
 * main's reading of each message, near a millisecond.
 */
const PICTURE_PIECE_BYTES = 1_048_576;

/** Bound outstanding IPC as well as task duration, stopping on cancellation or supersession. */
async function sendPieces<Part>(
  bridge: PlatformBridge,
  view: Window,
  signal: AbortSignal | undefined,
  parts: readonly Part[],
  pieceOf: (part: Part, index: number) => ClipboardPiece,
): Promise<boolean> {
  let index = 0;
  while (index < parts.length && !isReadAbandoned(signal)) {
    const host = bridge.native;
    if (!("sendClipboardPiece" in host)) return false;
    const accepted = await queueTaskIn(view, async () => {
      const hasTime = startSlice();
      const batch: Promise<boolean>[] = [];
      while (index < parts.length && !isReadAbandoned(signal)) {
        const part = parts[index];
        if (part === undefined) {
          throw new Error("A clipboard piece is missing.");
        }
        batch.push(host.sendClipboardPiece(pieceOf(part, index)));
        index += 1;
        if (batch.length >= 8 || !hasTime()) break;
      }
      return (await Promise.all(batch)).every(Boolean);
    });
    if (!accepted) return false;
  }
  return !isReadAbandoned(signal);
}
