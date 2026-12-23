// An artifact's whole payload through `artifact.read`: in one reply when it fits one message,
// else window by window at the version the first reply named. Windows are joined as bytes before
// any is read as text, because a window may end inside a character.

import { ARTIFACT_CHUNK_MAX_BYTES } from "@ai-sidekicks/contracts/artifacts/ingest";
import {
  decodeArtifactPayloadText,
  type ArtifactPayloadText,
} from "@ai-sidekicks/contracts/artifacts/payload-decoding";
import type {
  ArtifactReadRequest,
  ArtifactReadResponse,
} from "@ai-sidekicks/contracts/artifacts/operations";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";

import { refuse } from "#renderer/lib/refusal/contract.js";
import type { DaemonReply } from "../daemon/reply.js";

/** One `artifact.read` call, made the way its caller makes calls. */
export type ArtifactReadCall = (
  request: ArtifactReadRequest,
) => Promise<DaemonReply<ArtifactReadResponse>>;

/** A whole payload read: the first reply, and its bytes read as text or that they are not text. */
export interface ArtifactPayloadRead {
  /** The first reply, whose manifest and version every window was read against. */
  readonly reply: ArtifactReadResponse;
  readonly content: ArtifactPayloadText;
  /** The original bytes, for a picture or a file whose contents are binary. */
  readonly bytes: Uint8Array;
}

/** A picture, a PDF preview, or one window of a stored version for a viewer. */
export interface ArtifactPage {
  readonly reply: ArtifactReadResponse;
  readonly body:
    | { readonly kind: "picture"; readonly bytes: Uint8Array }
    | {
        readonly kind: "page";
        readonly text: string;
        readonly isBinary: boolean;
        readonly hasNext: boolean;
      };
}

/**
 * Read one artifact's whole payload. Answers the call's own refusal, or `payload-unreadable` when
 * a window comes back without its bytes or short of them. Bytes that are not UTF-8 are an answer,
 * on `content`.
 */
export async function readArtifactPayload(
  read: ArtifactReadCall,
  artifactId: ArtifactId,
  version?: number,
): Promise<DaemonReply<ArtifactPayloadRead>> {
  const first = await read({
    artifactId,
    ...(version === undefined ? {} : { version }),
    payloadSelection: { kind: "whole" },
  });
  if (first.status === "refused") {
    return first;
  }
  return completePayload(read, artifactId, first.value);
}

async function completePayload(
  read: ArtifactReadCall,
  artifactId: ArtifactId,
  reply: ArtifactReadResponse,
): Promise<DaemonReply<ArtifactPayloadRead>> {
  if (reply.payload?.length === reply.manifest.size) {
    return {
      status: "served",
      value: { reply, bytes: reply.payload, content: decodeArtifactPayloadText(reply.payload) },
    };
  }
  // Too large for one message: read it window by window, the version the first reply named.
  const size = reply.manifest.size;
  const joined = new Uint8Array(size);
  if (reply.payload !== undefined) joined.set(reply.payload);
  for (let offset = reply.payload?.length ?? 0; offset < size; offset += ARTIFACT_CHUNK_MAX_BYTES) {
    const length = Math.min(ARTIFACT_CHUNK_MAX_BYTES, size - offset);
    const windowReply = await read({
      artifactId,
      version: reply.versionNumber,
      payloadSelection: { kind: "range", offset, length },
    });
    if (windowReply.status === "refused") {
      return windowReply;
    }
    const bytes = windowReply.value.payload;
    if (bytes?.length !== length) {
      return unreadablePayload();
    }
    joined.set(bytes, offset);
  }
  return {
    status: "served",
    value: { reply, bytes: joined, content: decodeArtifactPayloadText(joined) },
  };
}

/** Overlap the next window by up to three bytes to preserve a split UTF-8 character. */
export const PAGE_BYTES: number = ARTIFACT_CHUNK_MAX_BYTES - 3;

/** Read only the displayed page. Subsequent pages pin the first reply's version. */
export async function readArtifactPage(
  read: ArtifactReadCall,
  artifactId: ArtifactId,
  page: number,
  version: number | undefined,
): Promise<DaemonReply<ArtifactPage>> {
  const offset = page * PAGE_BYTES;
  const result = await read({
    artifactId,
    ...(version === undefined ? {} : { version }),
    payloadSelection: { kind: "range", offset, length: ARTIFACT_CHUNK_MAX_BYTES },
  });
  if (result.status === "refused") return result;
  const reply = result.value;
  const bytes = reply.payload;
  if (bytes?.length !== Math.min(reply.manifest.size - offset, ARTIFACT_CHUNK_MAX_BYTES)) {
    return unreadablePayload();
  }
  const preview = reply.pdfPreview;
  if (reply.naturalSize !== undefined || preview !== undefined) {
    let picture = bytes;
    if (preview !== undefined || bytes.length !== reply.manifest.size) {
      const full =
        preview === undefined
          ? await completePayload(read, artifactId, reply)
          : await readArtifactPayload(read, preview.firstPageArtifactId);
      if (full.status === "refused") return full;
      picture = full.value.bytes;
    }
    return { status: "served", value: { reply, body: { kind: "picture", bytes: picture } } };
  }
  return {
    status: "served",
    value: { reply, body: readFileWindow(bytes, offset, reply.manifest.size) },
  };
}

/** Read one stored file or local pick, including a character that straddles this page's end. */
export function readFileWindow(
  bytes: Uint8Array,
  offset: number,
  size: number,
): Extract<ArtifactPage["body"], { kind: "page" }> {
  const start = offset === 0 ? 0 : boundary(bytes, 0);
  const end = boundary(bytes, PAGE_BYTES);
  const visible = bytes.subarray(start, end);
  const content = decodeArtifactPayloadText(visible);
  return {
    kind: "page",
    text: content.status === "text" ? content.text : visible.join(" "),
    isBinary: content.status === "opaque",
    hasNext: offset + end < size,
  };
}

function boundary(bytes: Uint8Array, index: number): number {
  let position = index;
  while (position < Math.min(bytes.length, index + 3) && ((bytes[position] ?? 0) & 0xc0) === 0x80) {
    position++;
  }
  return Math.min(bytes.length, position);
}

function unreadablePayload(): DaemonReply<never> {
  return {
    status: "refused",
    refusal: refuse(
      "artifacts",
      "payload-unreadable",
      "This artifact's stored bytes could not be read whole.",
    ),
  };
}
