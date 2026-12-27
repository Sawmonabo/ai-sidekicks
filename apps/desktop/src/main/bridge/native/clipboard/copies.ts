// The page's copies, written by main: a plain line, the text with a formatted flavor beside it, or
// a PNG picture, in one write, so a paste target picks the flavor it understands. The page names
// the system clipboard or Linux's selection one, which a middle-click pastes. A copy whose content
// comes after it was asked for, and every picture, sends its text and formatted flavor or its
// picture's bytes in pieces first, which main holds for one copy per clipboard, within bounds on
// its size and its count of pieces, until the write joins them or the page that sent them goes.
// It writes only while the clipboard holds what it held then and this app wrote nothing to it
// since, and its formatted flavor, coming after its text, joins it only while the system clipboard
// still holds that text and no newer late copy was asked for, so a newer copy stands. Main's
// thread routes every window's input, so work that grows with a copy (joining its pieces, reading
// what the clipboard holds, comparing it) runs a bounded chunk at a time, other tasks let in
// between; Electron's own read and write calls are one step each.

import { createHash } from "node:crypto";
import { setImmediate as nextTask } from "node:timers/promises";

import * as z from "zod/mini";

import { ClipboardPieces, type HeldClipboardCopy } from "#shared/clipboard-pieces.js";
import type { ClipboardPiece, ClipboardSnapshot } from "#shared/preload-api.js";
import {
  isClipboardText,
  MAIN_TASK_CHUNK,
  type ClipboardFlavors,
  type ClipboardHost,
  type ClipboardHosts,
} from "./host.js";

/** A page that sends a late copy's pieces: main lets its copies go once it is gone. */
export interface ClipboardPieceSender {
  readonly id: number;
  on(
    event: "did-fail-load",
    listener: (event: unknown, code: number, reason: string, url: string, main: boolean) => void,
  ): unknown;
  on(event: "did-navigate", listener: () => void): unknown;
  on(event: "render-process-gone", listener: () => void): unknown;
  once(event: "destroyed", listener: () => void): unknown;
}

/** The request was superseded or released while the page was sending pieces. */
export class ClipboardCopyReleased extends Error {
  public constructor() {
    super("A clipboard piece names a copy that is not held.");
  }
}

/** Main's two independent clipboards, each with at most one active late copy across all pages. */
export class ClipboardCopies {
  readonly #system: ClipboardWriter;
  readonly #selection: ClipboardWriter | undefined;
  readonly #pieces = new ClipboardPieces<CopyRequest>();
  readonly #watchedSenderIds = new Set<number>();

  public constructor(clipboards: ClipboardHosts) {
    this.#system = new ClipboardWriter(clipboards.system);
    this.#selection = clipboards.selection && new ClipboardWriter(clipboards.selection);
  }

  /** An immediate copy retires late work before waiting for any native write already in flight. */
  public async copyToClipboard(request: unknown, sender: ClipboardPieceSender): Promise<void> {
    const { content, clipboard } = copyRequestSchema.parse(request);
    const writer = this.#writerFor(clipboard);
    this.#watch(sender);
    const held = this.#pieces.heldFor(clipboard);
    if (held !== undefined) {
      this.#pieces.drop(held.copyId);
    }
    const { text, html } = content;
    await writer.write(
      html === undefined ? { "text/plain": text } : { "text/plain": text, "text/html": html },
      sender.id,
    );
  }

  /** Only the trusted console can request a Paste from this device. */
  public readClipboardText(): Promise<string> {
    return this.#system.host.readText();
  }

  /** Reserve this clipboard for the sender before reading it or accepting the first piece. */
  public async takeClipboardSnapshot(
    request: unknown,
    sender: ClipboardPieceSender,
  ): Promise<ClipboardSnapshot> {
    const { copyId, clipboard } = snapshotRequestSchema.parse(request);
    const writer = this.#writerFor(clipboard);
    this.#watch(sender);
    const copy = this.#pieces.begin(copyId, clipboard, new CopyRequest(sender.id));
    const isHeld = () => this.#pieces.heldFor(clipboard) === copy;
    try {
      copy.owner.digest = await writer.snapshot(isHeld);
      const digest = copy.owner.digest ?? "";
      return clipboard === undefined ? { digest } : { clipboard, digest };
    } catch (failure: unknown) {
      if (isHeld()) {
        this.#pieces.drop(copyId);
      }
      throw failure;
    }
  }

  /** Accept only pieces from the page that reserved this target and only in the current phase. */
  public takeClipboardPiece(request: unknown, sender: ClipboardPieceSender): void {
    const result = clipboardPieceSchema.safeParse(request);
    if (!result.success) {
      const name = pieceNameSchema.safeParse(request);
      if (name.success) this.#release(sender.id, name.data.copyId);
      throw result.error;
    }
    const piece = result.data;
    const copy = this.#pieces.heldFor(piece.clipboard);
    if (copy?.copyId !== piece.copyId || copy.owner.senderId !== sender.id) {
      throw new ClipboardCopyReleased();
    }
    if (
      copy.owner.phase !== "receiving" &&
      !(copy.owner.phase === "plain" && piece.flavor === "html")
    ) {
      this.#pieces.drop(piece.copyId);
      throw new Error("A clipboard piece came out of order.");
    }
    this.#pieces.take(piece);
    if (!copy.owner.countPiece(piece)) {
      this.#pieces.drop(piece.copyId);
      throw new Error("A clipboard copy is past main's bounds on its size or its count of pieces.");
    }
  }

  /** A page can let go of only its own requests. */
  public dropClipboardPieces(request: unknown, sender: ClipboardPieceSender): void {
    const { copyId, beforeWrite } = dropRequestSchema.parse(request);
    if (beforeWrite) {
      const copy = this.#pieces.heldFor(undefined);
      if (
        copy?.copyId !== copyId ||
        copy.owner.phase === "landing" ||
        copy.owner.phase === "plain"
      ) {
        return;
      }
    }
    this.#release(sender.id, copyId);
  }

  /** Commit the pieces once if the reservation, sender and original clipboard still match. */
  public async copyToClipboardUnlessChanged(
    request: unknown,
    sender: ClipboardPieceSender,
  ): Promise<boolean> {
    const { copyId, since } = unlessChangedRequestSchema.parse(request);
    const writer = this.#writerFor(since.clipboard);
    const copy = this.#pieces.heldFor(since.clipboard);
    if (
      copy?.copyId !== copyId ||
      copy.owner.senderId !== sender.id ||
      copy.owner.phase !== "receiving" ||
      (copy.text.length === 0 && copy.png.length === 0)
    ) {
      return false;
    }
    copy.owner.phase = "writing";
    const isHeld = () => this.#pieces.heldFor(since.clipboard) === copy;
    let canFormat = false;
    try {
      const flavors = await joinedFlavorsOf(copy, isHeld);
      if (
        flavors === undefined ||
        !isHeld() ||
        copy.owner.digest !== since.digest ||
        (await writer.snapshot(isHeld)) !== since.digest
      ) {
        return false;
      }
      if (!isHeld()) {
        return false;
      }
      // Electron has no compare-and-write. Recheck before entering its atomic native write.
      copy.owner.phase = "landing";
      await writer.write(flavors, sender.id);
      canFormat =
        isHeld() &&
        since.clipboard === undefined &&
        copy.png.length === 0 &&
        copy.html.length === 0;
      if (canFormat) {
        // Remember even the native format names so replacing plain text with a richer
        // representation of the same words prevents a late formatting write.
        const entries = await writer.host.readHeld().catch(() => []);
        if (!isHeld() || entries.length !== 1 || !entries[0] || !isClipboardText(entries[0])) {
          canFormat = false;
          return true;
        }
        copy.owner.plainTypes = entries[0].types;
        copy.owner.phase = "plain";
      }
      return true;
    } finally {
      if (!canFormat && isHeld()) {
        this.#pieces.drop(copyId);
      }
    }
  }

  /** Attach formatting only to the current sender's surviving plain-text write. */
  public async addClipboardFormatting(
    request: unknown,
    sender: ClipboardPieceSender,
  ): Promise<boolean> {
    const { copyId } = copyNamingSchema.parse(request);
    const copy = this.#pieces.heldFor(undefined);
    if (
      copy?.copyId !== copyId ||
      copy.owner.senderId !== sender.id ||
      copy.owner.phase !== "plain"
    ) {
      return false;
    }
    copy.owner.phase = "writing";
    const isHeld = () => this.#pieces.heldFor(undefined) === copy;
    try {
      if (copy.html.length === 0) {
        throw new Error("A clipboard copy's formatting was asked for before its pieces were sent.");
      }
      const html = await joinedInChunks(copy.html, isHeld);
      if (html === undefined || !isHeld()) {
        return false;
      }
      // A newer formatted copy can carry exactly the same plain text.
      const entries = await this.#system.host.readHeld();
      if (
        !isHeld() ||
        entries.length !== 1 ||
        entries[0] === undefined ||
        !isClipboardText(entries[0]) ||
        copy.owner.plainTypes.length !== entries[0].types.length ||
        entries[0].types.some((type, index) => type !== copy.owner.plainTypes[index]) ||
        !entries[0].types.includes("text/plain") ||
        entries[0].types.some((type) => type.startsWith("text/") && type !== "text/plain")
      ) {
        return false;
      }
      const text = await this.#system.host.readText();
      if (!isHeld() || !(await holdsPieces(text, copy.text, isHeld)) || !isHeld()) {
        return false;
      }
      await this.#system.write({ "text/plain": text, "text/html": html }, sender.id);
      return true;
    } finally {
      if (isHeld()) {
        this.#pieces.drop(copyId);
      }
    }
  }

  #writerFor(clipboard: "selection" | undefined): ClipboardWriter {
    const writer = clipboard === undefined ? this.#system : this.#selection;
    if (writer === undefined) {
      throw new Error("This system keeps no selection clipboard.");
    }
    return writer;
  }

  #release(senderId: number, copyId?: string): void {
    if (copyId === undefined) {
      this.#system.forget(senderId);
      this.#selection?.forget(senderId);
    }
    for (const clipboard of [undefined, "selection"] as const) {
      const copy = this.#pieces.heldFor(clipboard);
      if (copy?.owner.senderId === senderId && (copyId === undefined || copy.copyId === copyId)) {
        this.#pieces.drop(copy.copyId);
      }
    }
  }

  #watch(sender: ClipboardPieceSender): void {
    if (this.#watchedSenderIds.has(sender.id)) {
      return;
    }
    this.#watchedSenderIds.add(sender.id);
    sender.on("did-navigate", () => this.#release(sender.id));
    sender.on("did-fail-load", (_event, _code, _reason, _url, main) => {
      if (main) this.#release(sender.id);
    });
    sender.on("render-process-gone", () => this.#release(sender.id));
    sender.once("destroyed", () => {
      this.#watchedSenderIds.delete(sender.id);
      this.#release(sender.id);
    });
  }
}

/** The PNG signature, the eight bytes every PNG file opens with. */
const PNG_SIGNATURE = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a] as const;

/**
 * The longest text flavor a copy holds: V8's longest string, `2 ** 29 - 24` code units, since its
 * pieces are joined into one.
 */
const COPY_TEXT_MAX_LENGTH = 536_870_888;

/**
 * The most bytes of a copy's picture: the raw pixels of the largest canvas Chromium draws, 16,384
 * pixels square at four bytes a pixel.
 */
const COPY_PICTURE_MAX_BYTES = 1_073_741_824;

/**
 * The most pieces one copy holds, however short each one, which keeps main's lists of them small:
 * at eight bytes a list entry, 8 MiB.
 */
const COPY_MAX_PIECES = 1_048_576;

const copyIdSchema = z.string().check(z.minLength(1), z.maxLength(128));

const pieceNameSchema = z.object({ copyId: copyIdSchema });

const copyNamingSchema = z.strictObject({ copyId: copyIdSchema });

const dropRequestSchema = z.strictObject({
  copyId: copyIdSchema,
  beforeWrite: z.optional(z.literal(true)),
});

const clipboardContentSchema = z
  .strictObject({
    text: z.string(),
    html: z.optional(z.string()),
  })
  .check(z.refine(({ text, html }) => text.length + (html?.length ?? 0) <= MAIN_TASK_CHUNK));

const pieceIndexSchema = z.int().check(z.minimum(0));

const clipboardNameSchema = z.optional(z.literal("selection"));

// A piece is at most one of main's task chunks, so taking and joining it stays within one task.
const clipboardPieceSchema = z.union([
  z.strictObject({
    copyId: copyIdSchema,
    clipboard: clipboardNameSchema,
    flavor: z.enum(["text", "html"]),
    index: pieceIndexSchema,
    piece: z.string().check(z.maxLength(MAIN_TASK_CHUNK)),
  }),
  z.strictObject({
    copyId: copyIdSchema,
    clipboard: clipboardNameSchema,
    flavor: z.literal("png"),
    index: pieceIndexSchema,
    // A `Uint8Array` arrives over IPC on its own `ArrayBuffer`, never a shared one.
    piece: z
      .instanceof(Uint8Array<ArrayBuffer>)
      .check(
        z.refine(
          (bytes) =>
            bytes.buffer instanceof ArrayBuffer &&
            bytes.byteLength === bytes.buffer.byteLength &&
            bytes.byteLength <= MAIN_TASK_CHUNK,
        ),
      ),
  }),
]);

const copyRequestSchema = z.strictObject({
  content: clipboardContentSchema,
  clipboard: clipboardNameSchema,
});

const snapshotRequestSchema = z.strictObject({
  copyId: copyIdSchema,
  clipboard: clipboardNameSchema,
});

const unlessChangedRequestSchema = z.strictObject({
  copyId: copyIdSchema,
  since: z.strictObject({ clipboard: clipboardNameSchema, digest: z.string() }),
});

/** State of the single copy a page currently holds on this clipboard. */
class CopyRequest {
  public readonly senderId: number;
  public digest: string | undefined;
  public plainTypes: readonly string[] = [];
  public phase: "receiving" | "writing" | "landing" | "plain" = "receiving";
  #textLength = 0;
  #htmlLength = 0;
  #pictureBytes = 0;
  #pieceCount = 0;

  public constructor(senderId: number) {
    this.senderId = senderId;
  }

  /** Counts the piece and reports whether it stays within all of main's limits. */
  public countPiece(piece: ClipboardPiece): boolean {
    this.#pieceCount += 1;
    if (piece.flavor === "png") {
      this.#pictureBytes += piece.piece.byteLength;
    } else if (piece.flavor === "text") {
      this.#textLength += piece.piece.length;
    } else {
      this.#htmlLength += piece.piece.length;
    }
    return (
      this.#pieceCount <= COPY_MAX_PIECES &&
      this.#pictureBytes <= COPY_PICTURE_MAX_BYTES &&
      this.#textLength <= COPY_TEXT_MAX_LENGTH &&
      this.#htmlLength <= COPY_TEXT_MAX_LENGTH
    );
  }
}

/** Writes to one native clipboard in order. New requests wait only for writes, never old reads. */
class ClipboardWriter {
  public readonly host: ClipboardHost;
  #idle: PromiseWithResolvers<void> | undefined;
  #waiting: ClipboardWrite | undefined;
  #writeCount = 0;

  public constructor(host: ClipboardHost) {
    this.host = host;
  }

  /** The clipboard after earlier writes. An uncomparable or abandoned reading cannot authorize. */
  public async snapshot(isHeld: () => boolean): Promise<string | undefined> {
    const count = this.#writeCount;
    if (this.#idle !== undefined) {
      await this.#idle.promise;
      if (!isHeld()) {
        return undefined;
      }
    }
    const digest = await heldDigestOf(this.host, isHeld);
    return digest === undefined ? undefined : `${String(count)}:${digest}`;
  }

  /** One outstanding write and at most the latest waiting press. */
  public write(flavors: ClipboardFlavors, senderId: number): Promise<void> {
    this.#writeCount += 1;
    const result = Promise.withResolvers<void>();
    if (this.#idle === undefined) {
      this.#idle = Promise.withResolvers<void>();
      void this.#send({ flavors, senderId, result });
    } else {
      this.#waiting?.result.reject(new Error("A newer clipboard request replaced this one."));
      this.#waiting = { flavors, senderId, result };
    }
    return result.promise;
  }

  /** Retire queued work when the page goes away. Native writes already in progress cannot stop. */
  public forget(senderId: number): void {
    if (this.#waiting?.senderId !== senderId) return;
    this.#waiting.result.reject(new ClipboardCopyReleased());
    this.#waiting = undefined;
  }

  async #send(write: ClipboardWrite): Promise<void> {
    try {
      await this.host.write(write.flavors);
      write.result.resolve();
    } catch (failure: unknown) {
      write.result.reject(failure);
    }
    const next = this.#waiting;
    this.#waiting = undefined;
    if (next === undefined) {
      this.#idle?.resolve();
      this.#idle = undefined;
    } else {
      void this.#send(next);
    }
  }
}

interface ClipboardWrite {
  readonly senderId: number;
  readonly flavors: ClipboardFlavors;
  readonly result: PromiseWithResolvers<void>;
}

/**
 * The flavors of a late copy: its picture's pieces as one blob, or its text and formatted flavor
 * each joined from its pieces a chunk at a time; `undefined` once `isHeld` answers its pieces were
 * let go. Throws for a picture that is not a PNG.
 */
async function joinedFlavorsOf(
  copy: HeldClipboardCopy<CopyRequest>,
  isHeld: () => boolean,
): Promise<ClipboardFlavors | undefined> {
  if (copy.png.length > 0) {
    if (!opensWithPngSignature(copy.png)) {
      throw new Error("The picture is not a PNG.");
    }
    return { "image/png": new Blob([...copy.png], { type: "image/png" }) };
  }
  const text = await joinedInChunks(copy.text, isHeld);
  const html = copy.html.length === 0 ? undefined : await joinedInChunks(copy.html, isHeld);
  if (text === undefined || (copy.html.length > 0 && html === undefined)) {
    return undefined;
  }
  return html === undefined ? { "text/plain": text } : { "text/plain": text, "text/html": html };
}

/**
 * `pieces` joined, each chunk of them copied into one string in a task of its own and the chunks
 * linked, which copies nothing; `undefined` once `isHeld` answers the pieces were let go.
 */
async function joinedInChunks(
  pieces: readonly string[],
  isHeld: () => boolean,
): Promise<string | undefined> {
  let joined = "";
  let chunk: string[] = [];
  let chunkLength = 0;
  for (const piece of pieces) {
    if (chunk.length > 0 && chunkLength + piece.length > MAIN_TASK_CHUNK) {
      joined += chunk.join("");
      chunk = [];
      chunkLength = 0;
      await nextTask();
      if (!isHeld()) {
        return undefined;
      }
    }
    chunk.push(piece);
    chunkLength += piece.length;
  }
  return joined + chunk.join("");
}

/** Whether a picture's first bytes, across its first pieces, are the PNG signature. */
function opensWithPngSignature(pieces: readonly Uint8Array[]): boolean {
  let checked = 0;
  for (const piece of pieces) {
    for (const byte of piece.subarray(0, PNG_SIGNATURE.length - checked)) {
      if (byte !== PNG_SIGNATURE[checked]) {
        return false;
      }
      checked += 1;
    }
    if (checked === PNG_SIGNATURE.length) {
      return true;
    }
  }
  return false;
}

/**
 * Whether `text` is `pieces` joined, compared a chunk of pieces in a task; `false` once `isHeld`
 * answers the pieces were let go.
 */
async function holdsPieces(
  text: string,
  pieces: readonly string[],
  isHeld: () => boolean,
): Promise<boolean> {
  let offset = 0;
  let chunkLength = 0;
  for (const piece of pieces) {
    if (chunkLength + piece.length > MAIN_TASK_CHUNK) {
      chunkLength = 0;
      await nextTask();
      if (!isHeld()) {
        return false;
      }
    }
    if (!text.startsWith(piece, offset)) {
      return false;
    }
    offset += piece.length;
    chunkLength += piece.length;
  }
  return offset === text.length;
}

/**
 * A digest of each entry `host` holds: its flavor types and its text flavors' bytes, each counted
 * by its size so no two holdings run together. Never open an unrelated file or picture.
 * A flavor is read a chunk at a time, each chunk in a task of its own, which feeds one hash the
 * same bytes in the same order as one read would.
 */
async function heldDigestOf(
  host: ClipboardHost,
  isHeld: () => boolean,
): Promise<string | undefined> {
  const hash = createHash("sha256");
  for (const entry of await host.readHeld()) {
    if (!isHeld()) {
      return undefined;
    }
    hash.update(`entry:${String(entry.types.length)}\u0000`);
    for (const type of entry.types) {
      if (!isHeld()) {
        return undefined;
      }
      const bytes = type.startsWith("text/") ? await entry.read(type) : undefined;
      hash.update(`${type}\u0000${String(bytes?.size ?? 0)}\u0000`);
      for (let start = 0; bytes !== undefined && start < bytes.size; start += MAIN_TASK_CHUNK) {
        if (start > 0) {
          await nextTask();
        }
        if (!isHeld()) {
          return undefined;
        }
        const chunk = await bytes.slice(start, start + MAIN_TASK_CHUNK).arrayBuffer();
        hash.update(new Uint8Array(chunk));
      }
    }
  }
  return hash.digest("hex");
}
