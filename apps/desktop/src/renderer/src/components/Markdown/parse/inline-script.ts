import type { Text } from "mdast";

/** A short raised or lowered part of a word, kept distinct from a footnote on copy. */
export interface InlineScript extends Omit<Text, "type"> {
  type: "inlineScript";
  readonly tag: "sub" | "sup";
}

declare module "mdast" {
  interface PhrasingContentMap {
    inlineScript: InlineScript;
  }

  interface RootContentMap {
    inlineScript: InlineScript;
  }

  interface TextData {
    /** Marker pairs in this node's literal text. The parser's text and positions stay intact. */
    readonly scripts?: readonly ScriptRange[];
  }
}

/** Mark compact pairs attached to words, keeping approximate amounts and paths literal. */
export function markScripts(node: Text, source: string): void {
  const { value, position } = node;
  if (
    !/[~^]/u.test(value) ||
    position?.start.offset === undefined ||
    position.end.offset === undefined
  )
    return;
  const original = source.slice(position.start.offset, position.end.offset);
  const escapes = escapedMarkers(value, original);
  if (!escapes) return;
  const scripts: ScriptRange[] = [];
  for (const word of value.matchAll(/\S+/gu)) {
    if (/[/\\@]|\.[\p{L}\p{N}]/u.test(word[0])) continue;
    for (const match of word[0].matchAll(
      /(?:(?<=\p{L})~[\p{L}\p{M}\p{N}+\-−]+~(?!~)|(?<=[\p{L}\p{N})\]])\^[\p{L}\p{M}\p{N}+\-−]+\^(?!\^))/gu,
    )) {
      const start = word.index + match.index;
      const end = start + match[0].length;
      if (!escapes.has(start) && !escapes.has(end - 1)) scripts.push({ start, end });
    }
  }
  if (scripts.length) node.data = { ...node.data, scripts };
}

/** Split only the part left as prose after the screen has resolved any printed links. */
export function scriptRuns(
  text: string,
  scripts: readonly ScriptRange[],
  offset = 0,
): (Text | InlineScript)[] {
  let low = 0;
  let high = scripts.length;
  while (low < high) {
    const middle = Math.floor((low + high) / 2);
    if (scripts[middle]!.start < offset) low = middle + 1;
    else high = middle;
  }
  const runs: (Text | InlineScript)[] = [];
  let cursor = 0;
  for (let index = low; index < scripts.length; index++) {
    const script = scripts[index]!;
    const start = script.start - offset;
    const end = script.end - offset;
    if (end > text.length) break;
    if (cursor < start) runs.push({ type: "text", value: text.slice(cursor, start) });
    runs.push({
      type: "inlineScript",
      tag: text[start] === "^" ? "sup" : "sub",
      value: text.slice(start + 1, end - 1),
    });
    cursor = end;
  }
  if (cursor < text.length) runs.push({ type: "text", value: text.slice(cursor) });
  return runs;
}

/** Both delimiters, in the text's decoded UTF-16 offsets. */
interface ScriptRange {
  readonly start: number;
  readonly end: number;
}

/**
 * Markdown consumes a backslash before a marker. Match the markers in order, even across
 * other escaped characters. If decoding added a marker the correspondence is ambiguous.
 */
function escapedMarkers(value: string, original: string): Set<number> | undefined {
  const escaped = new Set<number>();
  if (value === original) return escaped;
  const raw = original.matchAll(/[~^]/gu);
  for (const marker of value.matchAll(/[~^]/gu)) {
    const next = raw.next();
    if (next.done || next.value[0] !== marker[0]) return undefined;
    if (original[next.value.index - 1] === "\\") escaped.add(marker.index);
  }
  return raw.next().done ? escaped : undefined;
}
