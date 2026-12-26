// Unified patch text in, `DiffModel` out (`diff` 9.0.0; `parsePatch` is called only here). A
// parsed line carries one whole-line segment; the split is derived per row by
// `intraline/segment-cache.ts`. The compared refs are the caller's, and the file's kind, mode and
// binary facts are carried from `StructuredPatch` rather than inferred from an empty hunk list.

// Subpath imports, not the package root: this module is on the initial import graph and the
// package declares no side-effect flag, so the root would pull every differ (character, word,
// line, sentence, css, json, array) into every launch.
import { parsePatch } from "diff/lib/patch/parse.js";
import type { StructuredPatch, StructuredPatchHunk } from "diff/lib/types.js";

import { hunkLines, withoutTrailingCarriageReturn } from "./hunk/lines.js";
import type { DiffModel, DiffFile, DiffFileChange } from "./model.js";

/** The compared states the caller names, carried onto the parsed model verbatim. */
export interface ComparedStates {
  readonly baseRef: string;
  readonly headRef: string;
}

/** Range counters shared by full patches and streamed Git windows. */
export type HunkRange = Pick<
  StructuredPatchHunk,
  "oldStart" | "newStart" | "oldLines" | "newLines"
>;

/** The name a unified patch's headers give a side of a file when there is no file there. */
const ABSENT_FILE_NAME = "/dev/null";

/** The git prefixes `diff --git` puts on a path, which are the tool's and not the path's. */
const GIT_PATH_PREFIXES = ["a/", "b/"] as const;

/**
 * Parse the sections of one saved file. A parser failure stays with that file. The parser
 * also accepts arbitrary text as metadata, so require a hunk or an actual header change.
 */
export function parseFilePatch(
  text: string,
  comparedStates: ComparedStates,
): readonly DiffFile[] | undefined {
  try {
    const { files } = parseUnifiedPatch(text, comparedStates);
    if (
      files.length > 0 &&
      files.every(
        (file) =>
          file.hunks.length > 0 ||
          file.binary ||
          file.modeChanged ||
          file.change.kind !== "modified",
      )
    )
      return files;
  } catch {
    // A parser error can contain a private path or a line of the patch.
  }
  return undefined;
}

/** Keep a damaged section of an attempt separate from its neighbors. */
export function parseAttemptPatch(text: string, comparedStates: ComparedStates): DiffModel {
  const files: DiffFile[] = [];
  if (text.trim() === "") return { ...comparedStates, files };
  for (const { file, section } of attemptFiles(text, comparedStates)) {
    const previous = files.at(-1);
    // Git emits a type change as two consecutive sections for the same path. A
    // damaged half may no longer carry its kind, but the path still identifies the pair.
    if (
      previous?.patch !== undefined &&
      section.startsWith("diff --git ") &&
      previous.path === file.path &&
      ((previous.change.kind === "deleted" && file.change.kind === "added") ||
        previous.patchUnavailable ||
        file.patchUnavailable)
    ) {
      const patch = previous.patch + section;
      files[files.length - 1] = {
        path: file.path,
        change: { kind: "modified" },
        modeChanged: true,
        patch,
        ...((previous.binary || file.binary) && { binary: true }),
        ...(previous.patchUnavailable || file.patchUnavailable
          ? unreadablePatch(patch)
          : { hunks: [...previous.hunks, ...file.hunks] }),
      };
    } else {
      files.push({ ...file, patch: section });
    }
  }
  return { ...comparedStates, files };
}

/** Keep a failed file's entire source available for copying, without any partial rows. */
export function unreadablePatch(rawPatch: string): Pick<DiffFile, "patchUnavailable" | "hunks"> {
  return { patchUnavailable: { reason: "unreadable", rawPatch }, hunks: [] };
}

/**
 * Turn unified patch text into the model both diff views render. `parsePatch` handles the
 * multi-file case, git extended headers and malformed-input rejection; the mapping after it
 * must be exact because a line's two numbers advance on different sides.
 */
export function parseUnifiedPatch(patchText: string, comparedStates: ComparedStates): DiffModel {
  const files: DiffFile[] = [];
  // diff 9 recognizes only Git's short binary header. Translate the full-patch marker
  // for this parse alone so the parser still assigns it to its own file, and a copy
  // keeps the original bytes. Hunk lines always carry a prefix before their text.
  const structuredPatches = parsePatch(
    patchText.replace(/\nGIT binary patch(?=\r?\n|$)/gu, "\nBinary files "),
  );
  const lines = patchText.split(PATCH_LINE_BREAK_PATTERN);
  let cursor = 0;
  for (const structuredPatch of structuredPatches) {
    let oldEnd = 1;
    let newEnd = 1;
    files.push({
      path: patchFilePath(structuredPatch),
      ...extendedHeaderChange(structuredPatch),
      hunks: structuredPatch.hunks.map((hunk) => {
        cursor = nextHunk(lines, cursor);
        const header = lines[cursor] ?? "";
        const declared = hunkHeader(header);
        if (!declared) throw new Error("The patch declares fewer `@@` headers than parsed hunks.");
        cursor += 1 + hunk.lines.length;
        checkHunk(hunk, declared, oldEnd, newEnd);
        oldEnd = hunk.oldStart + hunk.oldLines;
        newEnd = hunk.newStart + hunk.newLines;
        return {
          header: withoutTrailingCarriageReturn(header),
          // Empty: a unified patch has no representation for hidden context.
          precedingContext: [],
          lines: hunkLines(hunk.lines, hunk.oldStart, hunk.newStart),
        };
      }),
    });
  }
  if (nextHunk(lines, cursor) !== lines.length) throw new Error("The patch has an unread hunk.");
  return {
    baseRef: comparedStates.baseRef,
    headRef: comparedStates.headRef,
    files,
  };
}

/** Parse just the numeric range of a Git header, including an empty side. */
function hunkHeader(line: string): HunkRange | undefined {
  const match = HUNK_HEADER_PATTERN.exec(line);
  if (!match) return;
  const oldLines = Number(match[2] ?? 1);
  const newLines = Number(match[4] ?? 1);
  // Match diff's adjustment of a zero-count range to the next actual line.
  return {
    oldStart: Number(match[1]) + Number(oldLines === 0),
    newStart: Number(match[3]) + Number(newLines === 0),
    oldLines,
    newLines,
  };
}

/** Refuse an incomplete, empty, overlapping or unsafe range in a complete patch. */
function checkHunk(hunk: HunkRange, declared: HunkRange, oldEnd: number, newEnd: number): void {
  // diff 9 can turn a missing single line into a zero-length range. A truncated
  // patch must not look like a successful one-sided change.
  if (
    (hunk.oldLines === 0 && hunk.newLines === 0) ||
    hunk.oldLines !== declared.oldLines ||
    hunk.newLines !== declared.newLines ||
    hunk.oldStart < oldEnd ||
    hunk.newStart < newEnd ||
    !Number.isSafeInteger(hunk.oldStart + hunk.oldLines) ||
    !Number.isSafeInteger(hunk.newStart + hunk.newLines)
  )
    throw new Error("The patch has an invalid hunk range.");
}

/**
 * How a unified patch spells a hunk header. Anchored at the line start, so a body line such
 * as `-@@ -1 +1 @@` (which starts with its prefix) never matches. Both line counts are
 * optional, since a one-line range omits them; the section context after `@@` is not matched.
 */
const HUNK_HEADER_PATTERN = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/u;

/**
 * Where a patch's lines end, split exactly as the adopted parser splits them (`/\n/` only,
 * checked against `diff` 9.0.0's `patch/parse.js`). Headers are paired with hunks by ordinal
 * across two walks of one text, which is sound only if both walks agree line for line: a
 * lone `\r` inside a body line must not become a line break here that the parser lacks.
 */
const PATCH_LINE_BREAK_PATTERN = /\n/;

// The parser's explicit file markers always start a section. Keep any leading
// preamble with its first file, including the separator after an Index line.
function* markedSections(text: string): Generator<string> {
  let start = 0;
  let first = true;
  for (const marker of text.matchAll(
    /(?:^|(?<=\n))(?:diff --git |Index:[ \t]|diff(?: -r \w+)+[ \t])/gu,
  )) {
    const before = text.slice(start, marker.index);
    if (!first || /(?:^|\n)(?:---\s|\+\+\+\s|@@)/u.test(before)) {
      yield before;
      start = marker.index;
    }
    first = false;
  }
  yield text.slice(start);
}

function* attemptFiles(
  text: string,
  comparedStates: ComparedStates,
): Generator<{ file: DiffFile; section: string }> {
  for (const section of markedSections(text)) {
    const parsed = parseFilePatch(section, comparedStates);
    // diff 9 can assign a plain sibling's headers to a preceding binary file.
    const hasHeadersAfterBinary = parsed?.[0]?.binary && /\n---\s/u.test(section);
    if (parsed?.length === 1 && parsed[0] && !hasHeadersAfterBinary) {
      yield { file: parsed[0], section };
      continue;
    }
    // Even a Git section can be followed by a plain file without another diff marker.
    // Slice the original text for copying and reuse the parser's files when they line up.
    const parts = plainSections(section);
    if (parts.length === 1) {
      yield { file: failedSection(section), section };
      continue;
    }
    for (const [index, part] of parts.entries()) {
      const file =
        parsed?.length === parts.length ? parsed[index] : parseFilePatch(part, comparedStates)?.[0];
      yield { file: file ?? failedSection(part), section: part };
    }
  }
}

// Unlike a Git section header, a pair of plain file headers can be real hunk
// content: a removed line starting with "-- " and an added one starting with "++ ".
function plainSections(text: string): string[] {
  const lines = text.split(PATCH_LINE_BREAK_PATTERN);
  const sections: string[] = [];
  let start = 0;
  let offset = 0;
  let named = false;
  let oldLeft = 0;
  let newLeft = 0;
  let oldEnd = 1;
  let newEnd = 1;
  for (const [index, line] of lines.entries()) {
    const header = hunkHeader(line);
    const paired = fileHeaders(lines, index);
    const next = paired ? hunkHeader(lines[index + 2] ?? "") : undefined;
    // A pair can finish an intact hunk. A following range that goes backwards
    // instead names a new file after a truncated hunk.
    const startsFile =
      next && (oldLeft !== 1 || newLeft !== 1 || next.oldStart < oldEnd || next.newStart < newEnd);
    if (line.startsWith("Binary files ") || /^GIT binary patch\r?$/u.test(line)) {
      // A binary change is complete without file headers or a hunk.
      named = true;
    } else if (header) {
      // A Git marker can supply the path without a separate pair of file headers.
      named = true;
      oldLeft = header.oldLines;
      newLeft = header.newLines;
      oldEnd = header.oldStart + oldLeft;
      newEnd = header.newStart + newLeft;
    } else if (
      (paired && (oldLeft <= 0 || newLeft <= 0 || startsFile)) ||
      (oldLeft <= 0 &&
        newLeft <= 0 &&
        (/^---\s/u.test(line) || (/^\+\+\+\s/u.test(line) && !fileHeaders(lines, index - 1))))
    ) {
      if (named) {
        sections.push(text.slice(start, offset));
        start = offset;
      }
      named = true;
      oldLeft = 0;
      newLeft = 0;
    } else if (oldLeft > 0 || newLeft > 0) {
      if (line.startsWith("-")) oldLeft--;
      else if (line.startsWith("+")) newLeft--;
      else if (line.startsWith(" ") || !line) {
        oldLeft--;
        newLeft--;
      } else if (!line.startsWith("\\")) {
        oldLeft = 0;
        newLeft = 0;
      }
    }
    offset += line.length + 1;
  }
  sections.push(text.slice(start));
  return sections;
}

function fileHeaders(lines: readonly string[], index: number): boolean {
  return /^---\s/u.test(lines[index] ?? "") && /^\+\+\+\s/u.test(lines[index + 1] ?? "");
}

// Recover the file name independently of a broken hunk. Never use a provider
// header as an editor or gap-read grant.
function failedSection(section: string): DiffFile {
  const header = /(?:^|\n)(diff --git [^\n]*|---[ \t][^\n]*\n\+\+\+[ \t][^\n]*)/u.exec(
    section,
  )?.[1];
  const file = header && parsePatch(withoutTrailingCarriageReturn(header))[0];
  if (!file) {
    const path =
      /(?:^|\n)(?:---|\+\+\+|Index:|diff(?: -r \w+)+)[ \t]([^\n\r\t]+)/u.exec(section)?.[1] ??
      ABSENT_FILE_NAME;
    return { path, change: { kind: "modified" }, ...unreadablePatch(section) };
  }
  return {
    path: patchFilePath(file),
    ...extendedHeaderChange(file),
    ...unreadablePatch(section),
  };
}

// Between parsed hunks, only a paired file header may look like signed body lines.
// diff 9 skips other signed lines as metadata, even on an otherwise empty addition.
function nextHunk(lines: readonly string[], start: number): number {
  for (let index = start; index < lines.length; index += 1) {
    const line = lines[index] ?? "";
    if (line.startsWith("@@")) return index;
    if (fileHeaders(lines, index)) {
      index += 1;
    } else if (/^[+-]/u.test(line)) {
      throw new Error("The patch has lines outside a hunk.");
    }
  }
  return lines.length;
}

/**
 * The path a parsed file is rendered under. The new side wins (a rename's new name is where
 * the file is); the old side is used only for a deletion. The `a/` and `b/` prefixes are
 * stripped only on a git-style patch, since elsewhere `b/` is part of the path.
 */
function patchFilePath(structuredPatch: StructuredPatch): string {
  const newFileName = structuredPatch.newFileName ?? ABSENT_FILE_NAME;
  const named = newFileName === ABSENT_FILE_NAME ? structuredPatch.oldFileName : newFileName;
  return renderedPath(structuredPatch, named ?? ABSENT_FILE_NAME);
}

/**
 * One side's path as a diff view draws it. Shared by both sides because a rename renders the
 * old path too, and two copies of the strip rule could re-root one of them.
 */
function renderedPath(structuredPatch: StructuredPatch, path: string): string {
  if (structuredPatch.isGit !== true) {
    return path;
  }
  for (const prefix of GIT_PATH_PREFIXES) {
    if (path.startsWith(prefix)) {
      return path.slice(prefix.length);
    }
  }
  return path;
}

/** The extended-header members `DiffFile` carries, as a spreadable partial. */
type ExtendedHeaderChange = Pick<DiffFile, "change" | "modeChanged" | "binary">;

/**
 * What a file's headers declared, read off the parsed structure. Members are spread in rather
 * than assigned `undefined`: under `exactOptionalPropertyTypes` that is a different type from
 * absent, and presence is the claim.
 *
 * A mode change needs both sides and a difference: `parsePatch` also fills one mode for a
 * created or deleted file, which did not change mode.
 */
function extendedHeaderChange(structuredPatch: StructuredPatch): ExtendedHeaderChange {
  const { oldMode, newMode } = structuredPatch;
  return {
    change: fileChangeOf(structuredPatch),
    ...(oldMode !== undefined && newMode !== undefined && oldMode !== newMode
      ? { modeChanged: true }
      : {}),
    ...(structuredPatch.isBinary === true ? { binary: true } : {}),
  };
}

/**
 * What happened to a file, as its patch says it where nothing else names the kind: git's
 * `rename from`, `new file mode` and `deleted file mode` headers, or a side named `/dev/null`. A
 * copy is added: its source stays where it was and the copy is a new path.
 */
function fileChangeOf(structuredPatch: StructuredPatch): DiffFileChange {
  const { oldFileName, newFileName } = structuredPatch;
  if (structuredPatch.isRename === true && oldFileName !== undefined) {
    return { kind: "renamed", renamedFrom: renderedPath(structuredPatch, oldFileName) };
  }
  if (
    structuredPatch.isCreate === true ||
    structuredPatch.isCopy === true ||
    oldFileName === ABSENT_FILE_NAME
  ) {
    return { kind: "added" };
  }
  if (structuredPatch.isDelete === true || newFileName === ABSENT_FILE_NAME) {
    return { kind: "deleted" };
  }
  return { kind: "modified" };
}
