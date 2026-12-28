// The exact byte windows of one stored version. File panes read just the ranges they need.
// Consumers that require a whole payload join the bytes before decoding text.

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

/** A resolved version stays fixed even as its path gains more versions. */
export type SelectedArtifact = Pick<ArtifactReadResponse, "manifest" | "versionNumber">;

/** A window may end inside a character. The consumer chooses how to continue decoding it. */
export interface ArtifactWindow {
  readonly reply: ArtifactReadResponse;
  readonly bytes: Uint8Array;
}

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

/** A shared folder's original can change owners if a session is purged during the read. */
export function matchesSelectedArtifact(
  reply: ArtifactReadResponse,
  expected: SelectedArtifact,
): boolean {
  return (
    reply.versionNumber === expected.versionNumber &&
    reply.manifest.id === expected.manifest.id &&
    reply.manifest.sessionId === expected.manifest.sessionId &&
    reply.manifest.digest === expected.manifest.digest &&
    reply.manifest.size === expected.manifest.size
  );
}

/** Read one bounded range. A download already knows the selection at the first byte. */
export async function readArtifactWindow(
  read: ArtifactReadCall,
  artifactId: ArtifactId,
  version: number | undefined,
  offset: number,
  length: number = ARTIFACT_CHUNK_MAX_BYTES,
  expected?: SelectedArtifact,
): Promise<DaemonReply<ArtifactWindow>> {
  const result = await read({
    artifactId,
    ...(version === undefined ? {} : { version }),
    payloadSelection: { kind: "range", offset, length },
  });
  if (result.status === "refused") return result;
  const reply = result.value;
  const bytes = reply.payload;
  if (
    (version !== undefined && reply.versionNumber !== version) ||
    (expected !== undefined && !matchesSelectedArtifact(reply, expected)) ||
    bytes?.length !== Math.min(reply.manifest.size - offset, length)
  ) {
    return unreadablePayload();
  }
  return { status: "served", value: { reply, bytes } };
}

/**
 * Read one artifact's whole payload. Answers the call's own refusal, or `payload-unreadable` when
 * a window comes back without its bytes or short of them. Bytes that are not UTF-8 are an answer,
 * on `content`.
 */
export async function readArtifactPayload(
  read: ArtifactReadCall,
  artifactId: ArtifactId,
): Promise<DaemonReply<ArtifactPayloadRead>> {
  const first = await read({
    artifactId,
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
    const windowReply = await readArtifactWindow(
      read,
      artifactId,
      reply.versionNumber,
      offset,
      length,
      reply,
    );
    if (windowReply.status === "refused") {
      return windowReply;
    }
    joined.set(windowReply.value.bytes, offset);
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
  const result = await readArtifactWindow(read, artifactId, version, offset);
  if (result.status === "refused") return result;
  const { reply, bytes } = result.value;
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
  const start = offset === 0 ? 0 : artifactTextBoundary(bytes, 0);
  const end = artifactTextBoundary(bytes);
  const visible = bytes.subarray(start, end);
  const content = decodeArtifactPayloadText(visible, offset + start);
  return {
    kind: "page",
    text: content.status === "text" ? content.text : visible.join(" "),
    isBinary: content.status === "opaque",
    hasNext: offset + end < size,
  };
}

/** The first complete UTF-8 boundary at or after a text page's byte target. */
export function artifactTextBoundary(bytes: Uint8Array, index: number = PAGE_BYTES): number {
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
