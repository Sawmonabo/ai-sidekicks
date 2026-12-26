// Unified patch text in, `DiffModel` out (`diff` 9.0.0; `parsePatch` is called only here). A
// parsed line carries one whole-line segment; the split is derived per row by
// `intraline/segment-cache.ts`. The compared refs are the caller's, and the file's kind, mode and
// binary facts are carried from `StructuredPatch` rather than inferred from an empty hunk list.

// Subpath imports, not the package root: this module is on the initial import graph and the
// package declares no side-effect flag, so the root would pull every differ (character, word,
// line, sentence, css, json, array) into every launch.
import { parsePatch } from "diff/lib/patch/parse.js";
import type { StructuredPatch } from "diff/lib/types.js";

import { hunkLines, withoutTrailingCarriageReturn } from "./hunk/lines.js";
import type { DiffModel, DiffFile, DiffFileChange } from "./model.js";

/** The compared states the caller names, carried onto the parsed model verbatim. */
export interface ComparedStates {
  readonly baseRef: string;
  readonly headRef: string;
}

/** The name a unified patch's headers give a side of a file when there is no file there. */
const ABSENT_FILE_NAME = "/dev/null";

/** The git prefixes `diff --git` puts on a path, which are the tool's and not the path's. */
const GIT_PATH_PREFIXES = ["a/", "b/"] as const;

/**
 * Turn unified patch text into the model both diff views render. `parsePatch` handles the
 * multi-file case, git extended headers and malformed-input rejection; the mapping after it
 * must be exact because a line's two numbers advance on different sides.
 */
export function parseUnifiedPatch(patchText: string, comparedStates: ComparedStates): DiffModel {
  const files: DiffFile[] = [];
  // Consumed in the order `parsePatch` returns hunks: the nth declared header belongs to the
  // nth parsed hunk across every file.
  const declaredHeaders = declaredHunkHeaders(patchText);
  // diff 9 recognizes only Git's short binary header. Translate the full-patch marker
  // for this parse alone so the parser still assigns it to its own file, and a copy
  // keeps the original bytes. Hunk lines always carry a prefix before their text.
  const structuredPatches = parsePatch(
    patchText.replace(/\nGIT binary patch(?=\r?\n|$)/gu, "\nBinary files "),
  );
  let hunkOrdinal = 0;
  for (const structuredPatch of structuredPatches) {
    files.push({
      path: patchFilePath(structuredPatch),
      ...extendedHeaderChange(structuredPatch),
      hunks: structuredPatch.hunks.map((hunk) => {
        const header = declaredHeaders[hunkOrdinal];
        hunkOrdinal += 1;
        if (header === undefined) {
          // The parser reads every line that starts `@@` as a hunk, and the header scan only a
          // well-formed one, so the scan can fall short but never run over. A throw, not a
          // fallback: a header composed from the numbers would look like a declared one.
          throw new Error(
            `the patch declares fewer \`@@\` headers (` +
              `${String(declaredHeaders.length)}) than it parsed hunks`,
          );
        }
        return {
          header,
          // Empty: a unified patch has no representation for hidden context.
          precedingContext: [],
          lines: hunkLines(hunk.lines, hunk.oldStart, hunk.newStart),
        };
      }),
    });
  }
  return {
    baseRef: comparedStates.baseRef,
    headRef: comparedStates.headRef,
    files,
  };
}

/**
 * How a unified patch spells a hunk header. Anchored at the line start, so a body line such
 * as `-@@ -1 +1 @@` (which starts with its prefix) never matches. Both line counts are
 * optional, since a one-line range omits them; the section context after `@@` is not matched.
 */
const HUNK_HEADER_PATTERN = /^@@ -\d+(?:,\d+)? \+\d+(?:,\d+)? @@/;

/**
 * Where a patch's lines end, split exactly as the adopted parser splits them (`/\n/` only,
 * checked against `diff` 9.0.0's `patch/parse.js`). Headers are paired with hunks by ordinal
 * across two walks of one text, which is sound only if both walks agree line for line: a
 * lone `\r` inside a body line must not become a line break here that the parser lacks.
 */
const PATCH_LINE_BREAK_PATTERN = /\n/;

/**
 * Every `@@` header the patch text declares, in order, verbatim including the section
 * context after the closing `@@`. Read from the raw text because `StructuredPatchHunk` keeps
 * only four numbers and the body lines.
 */
function declaredHunkHeaders(patchText: string): readonly string[] {
  const headers: string[] = [];
  for (const line of patchText.split(PATCH_LINE_BREAK_PATTERN)) {
    if (HUNK_HEADER_PATTERN.test(line)) {
      headers.push(withoutTrailingCarriageReturn(line));
    }
  }
  return headers;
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
