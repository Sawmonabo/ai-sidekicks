import type { SessionStreamPiece } from "@ai-sidekicks/contracts/session/methods";
import type { BlockCutFailure } from "@ai-sidekicks/contracts/transcript/row";

import { PackedText } from "#renderer/lib/text/packed.js";
import { joinBlockStarts } from "../entities/projected-content.js";
import type { ProjectedRowContent, ProjectedSessionEvent } from "../entities/vocabulary.js";

/** The packed text a live row and its reveal cursor share until the daemon ends the row. */
export class StreamedText extends PackedText {
  public readonly owner: string | undefined;
  public readonly initialLength: number;
  #isComplete = false;
  #failure: BlockCutFailure | undefined;
  #starts: Uint8Array[] = [];
  #blockStarts: Uint8Array | undefined;

  public constructor(owner: string | undefined, previous: AvailableBody | undefined) {
    super();
    this.owner = owner;
    if (previous !== undefined) {
      for (const chunk of previous.body.chunks()) this.append(chunk);
      if (previous.body instanceof StreamedText && !previous.body.isComplete) {
        this.#starts = [...previous.body.#starts];
        this.#failure = previous.body.#failure;
      } else {
        this.#collect(previous);
      }
    }
    this.initialLength = this.length;
  }

  /** The complete row's offsets, visible to a block reader prepared while it was live. */
  public get blockStarts(): Uint8Array | undefined {
    return this.#blockStarts;
  }

  public get isComplete(): boolean {
    return this.#isComplete;
  }

  /** Record newly frozen block starts once, joining the byte arrays only when the row ends. */
  public update(
    cut: Pick<SessionStreamPiece, "blockStarts" | "blockCutFailure">,
    isComplete: boolean,
  ): AvailableBody {
    this.#collect(cut);
    const starts = isComplete ? joinBlockStarts(this.#starts) : undefined;
    if (isComplete) {
      this.#starts = [];
      this.#blockStarts = starts;
      this.#isComplete = true;
      this.seal();
    }
    return {
      status: "available",
      body: this,
      contentLength: this.byteLength,
      ...(starts === undefined ? {} : { blockStarts: starts }),
      ...(this.#failure === undefined ? {} : { blockCutFailure: this.#failure }),
    };
  }

  #collect(cut: Pick<SessionStreamPiece, "blockStarts" | "blockCutFailure">): void {
    this.#failure ??= cut.blockCutFailure;
    if (this.#failure !== undefined) {
      this.#starts = [];
    } else if (cut.blockStarts !== undefined) {
      this.#starts.push(cut.blockStarts);
    }
  }
}

/** A child opened mid-reply needs its own growing source. A finished source can be shared. */
export function childTranscriptRow(
  row: ProjectedSessionEvent,
  childRunId: string,
): ProjectedSessionEvent {
  const content = row.content;
  if (
    content?.status !== "available" ||
    !(content.body instanceof StreamedText) ||
    content.body.isComplete ||
    content.body.owner === childRunId
  ) {
    return row;
  }
  return { ...row, content: { ...content, body: new StreamedText(childRunId, content) } };
}

/**
 * Place a change in the held window. A continuation updates its first event in place, even across
 * intervening tools or another run. A child window can follow independently of its parent's tail.
 */
export function appendTranscriptChange(
  rows: ProjectedSessionEvent[],
  event: ProjectedSessionEvent,
  childRunId?: string,
): void {
  const { piece, endedRows, ...envelope } = event;
  if (piece === undefined) {
    rows.push(endedRows === undefined ? event : envelope);
  } else {
    const index = rows.findLastIndex((row) => row.id === piece.rowId);
    const previous = rows[index];
    const content = bodyAfter(previous?.content, piece, childRunId);
    const row = {
      ...(previous ?? envelope),
      id: piece.rowId,
      content,
      joinedThrough: event.sequence,
      ...(event.childRunSummary === undefined ? {} : { childRunSummary: event.childRunSummary }),
    };
    if (previous === undefined) rows.push(row);
    else rows[index] = row;
  }
  for (const end of endedRows ?? []) {
    const index = rows.findLastIndex((row) => row.id === end.rowId);
    const row = rows[index];
    if (row?.content?.status !== "available") continue;
    const { body } = row.content;
    if (body instanceof StreamedText && body.isComplete) continue;
    const text = growingTextOf(row.content, childRunId);
    rows[index] = { ...row, content: text.update(end, true) };
  }
}

type AvailableBody = Extract<ProjectedRowContent, { status: "available" }>;

function bodyAfter(
  previous: ProjectedRowContent | undefined,
  piece: SessionStreamPiece,
  childRunId: string | undefined,
): ProjectedRowContent {
  const { offset, content } = piece;
  if (previous?.status === "unavailable") return previous;
  if (content.status === "unavailable") return content;
  const held =
    previous?.status === "available" ? previous.body.byteLength : (previous?.contentLength ?? 0);
  // A history page can already include this piece. A gap needs the whole row from body.read.
  if (previous !== undefined && held > offset) return previous;
  if (content.status === "large" || previous?.status === "large" || held !== offset) {
    const size =
      content.status === "large"
        ? content.contentLength
        : (content.contentLength ?? new TextEncoder().encode(content.body).length);
    return { status: "large", contentLength: offset + size };
  }
  const text = growingTextOf(previous, childRunId);
  text.append(content.body);
  return text.update(piece, false);
}

function growingTextOf(
  previous: AvailableBody | undefined,
  owner: string | undefined,
): StreamedText {
  const body = previous?.body;
  return body instanceof StreamedText && !body.isComplete && body.owner === owner
    ? body
    : new StreamedText(owner, previous);
}
