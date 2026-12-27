import { ARTIFACT_CHUNK_MAX_BYTES } from "@ai-sidekicks/contracts/artifacts/ingest";
import type {
  SessionAttachmentCoverRequest,
  SessionAttachmentPreviewChunk,
} from "@ai-sidekicks/contracts/session/draft";
import { digest, hex } from "../encoding.js";

/** The File stays local until a real session can take it. Only still pictures have a cover digest. */
export interface BrowserPick extends Omit<SessionAttachmentPreviewChunk, "bytes" | "digest"> {
  readonly bytes: Uint8Array<ArrayBuffer>;
  readonly ref: File;
  readonly digest?: string;
}

/** A text window or the dimensions of the same picked picture the browser displays. */
export async function previewPick(
  ref: File,
  offset = 0,
  signal?: AbortSignal,
): Promise<BrowserPick> {
  signal?.throwIfAborted();
  const bytes = new Uint8Array(
    await ref.slice(offset, offset + ARTIFACT_CHUNK_MAX_BYTES).arrayBuffer(),
  );
  signal?.throwIfAborted();
  const base = { ref, bytes, mimeType: ref.type, sizeBytes: ref.size };
  if (offset !== 0 || !ref.type.startsWith("image/")) return base;
  const image = await createImageBitmap(ref);
  const naturalSize = { width: image.width, height: image.height };
  image.close();
  if (!canCover(bytes)) return { ...base, naturalSize };
  const original = bytes.length === ref.size ? bytes : new Uint8Array(await ref.arrayBuffer());
  const fingerprint = hex(await digest(original));
  signal?.throwIfAborted();
  return { ...base, naturalSize, digest: fingerprint };
}

/** A cover replaces the pick itself, so later Send cannot upload any hidden pixels. */
export async function coverPick(
  file: File,
  expected: string,
  boxes: SessionAttachmentCoverRequest["boxes"],
): Promise<File> {
  const bytes = new Uint8Array(await file.arrayBuffer());
  if (!canCover(bytes) || hex(await digest(bytes)) !== expected)
    throw new Error("This picture changed.");
  const image = await createImageBitmap(new Blob([bytes], { type: file.type }));
  try {
    const canvas = document.createElement("canvas");
    canvas.width = image.width;
    canvas.height = image.height;
    const draw = canvas.getContext("2d");
    if (!draw) throw new Error("Couldn't cover picture");
    draw.drawImage(image, 0, 0);
    draw.fillStyle = "black";
    for (const { x, y, width, height } of boxes) {
      if (
        x < 0 ||
        y < 0 ||
        width <= 0 ||
        height <= 0 ||
        x + width > image.width ||
        y + height > image.height
      )
        throw new Error("This picture changed.");
      draw.fillRect(x, y, width, height);
    }
    const blob = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, "image/png"));
    if (!blob) throw new Error("Couldn't cover picture");
    return new File([blob], file.name, { type: blob.type });
  } finally {
    image.close();
  }
}

function canCover(first: Uint8Array): boolean {
  if (first[0] === 0xff && first[1] === 0xd8 && first[2] === 0xff) return true;
  // Animated PNG declares acTL before the first IDAT. If the first window
  // cannot establish a still picture, preserve it untouched for the machine.
  if (![137, 80, 78, 71, 13, 10, 26, 10].every((value, index) => first[index] === value))
    return false;
  const data = new DataView(first.buffer, first.byteOffset, first.length);
  for (let at = 8; at + 8 <= first.length; at += 12 + data.getUint32(at)) {
    const tag = data.getUint32(at + 4);
    if (tag === 0x6163544c) return false;
    if (tag === 0x49444154) return true;
  }
  return false;
}
