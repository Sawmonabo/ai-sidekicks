import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import { isToolBodyEvent } from "../rows/kind.js";
import { toolRowHeadingOf } from "../rows/tool-heading.js";

/** A projected read and its resolved file. */
export interface FileRead {
  readonly row: ProjectedTranscriptRow;
  readonly file: TranscriptFile;
}

/** Source rows stay distinct even when their file links coincide. */
export interface ReadStretch {
  readonly key: string;
  readonly members: readonly FileRead[];
  readonly openedKeys: readonly string[];
}

/** Each disclosure and the source ids a press or search can reveal. */
export interface ReadStretches {
  readonly byKey: ReadonlyMap<string, ReadStretch>;
  readonly hiddenByRowId: ReadonlyMap<string, string>;
}

/** Find can open a member before its window has moved onto it. */
export function readDisclosureKey(rowId: string): string {
  return `reads:${rowId}`;
}

/** A Read from a named file, never a generic tool, a list operation or a review decision. */
export function fileReadOf(row: ProjectedTranscriptRow | undefined): FileRead | undefined {
  if (
    !row ||
    !isToolBodyEvent(row.type) ||
    row.sessionTool ||
    row.toolDecision ||
    row.kind === "general" ||
    row.unseen !== undefined
  )
    return undefined;
  const heading = toolRowHeadingOf(row);
  if (
    !heading.isFileRead ||
    heading.word !== "Read" ||
    !heading.file ||
    heading.family ||
    heading.server ||
    heading.patchCall
  )
    return undefined;
  return { row, file: heading.file };
}
