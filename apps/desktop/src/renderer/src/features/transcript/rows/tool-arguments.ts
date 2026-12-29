import { parseTree, type Node, type ParseError } from "jsonc-parser";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { holdsToolInput, isSessionTool, type toolRowHeadingOf } from "./tool-heading.js";

/** Each value on its own line, or a large input awaiting the person's press. */
export type ToolArguments =
  | {
      readonly kind: "text";
      readonly text: string;
      /** Keep the complete original input for copy, including order and number spellings. */
      readonly source?: string;
      readonly description?: string | undefined;
      /** The complete invocation minus the single value visible in the heading. */
      readonly details?: string | undefined;
    }
  | { readonly kind: "large"; readonly contentLength: number };

/** The invocation stays on the opening event when a result replaces the row's body. */
export function toolArguments(
  row: ProjectedTranscriptRow,
  subject?: string,
): ToolArguments | undefined {
  if (isSessionTool(row)) return undefined;
  if (row.editedAction !== undefined) return { kind: "text", text: row.editedAction };
  const source = holdsToolInput(row) ? row.content : row.toolResult?.arguments;
  if (source?.status === "large") {
    return { kind: "large", contentLength: source.contentLength };
  }
  if (source?.status !== "available" || source.body.length === 0) return undefined;
  return argumentLines(source.body.slice(0), subject);
}

/** The subject already carries a short, literal invocation. */
export function argumentBody(
  input: ToolArguments | undefined,
  subject: string | undefined,
): string {
  if (input?.kind !== "text") return "";
  if (subject !== undefined && input.details !== undefined) return input.details;
  return input.text === subject && !input.text.includes("\n") ? "" : input.text;
}

/** The compact row and its offscreen copy show the same subject. A file link keeps
 * its actual destination, and opening the call reveals the full path or command. */
export function compactSubject(
  heading: ReturnType<typeof toolRowHeadingOf>,
  input: ToolArguments | undefined,
): string {
  if (heading.isFileRead) return lastPathSegment(heading.argument) || heading.argument;
  if (heading.file || input?.kind !== "text") return heading.argument;
  return input.description || heading.argument;
}

// A command, path or prompt can be plain text. Use the syntax tree for structured
// calls so a repeated field or a long number keeps its original spelling.
function argumentLines(source: string, subject: string | undefined): ToolArguments | undefined {
  const literal = { kind: "text", text: source } as const;
  if (!/^\s*(?:\[|\{)/u.test(source)) return literal;
  const errors: ParseError[] = [];
  let root: Node | undefined;
  try {
    root = parseTree(source, errors, { disallowComments: true });
  } catch (error) {
    // Arbitrarily deep provider data may exceed the parser's stack.
    if (error instanceof RangeError) return literal;
    throw error;
  }
  if (!root || errors.length || !root.children) return literal;
  if (!root.children.length) return undefined;
  const valueOf = (node: Node): string =>
    node.type === "string" && typeof node.value === "string"
      ? node.value
      : source.slice(node.offset, node.offset + node.length);
  const named = (field: Node, expandList: boolean): string => {
    const [name, value] = field.children ?? [];
    if (!name || !value) return valueOf(field);
    const label = valueOf(name);
    if (expandList && value.type === "array" && value.children?.length) {
      return [label + ":", ...value.children.map(itemOf)].join("\n");
    }
    return `${label}: ${valueOf(value)}`;
  };
  function itemOf(node: Node): string {
    return node.type === "object" && node.children?.length
      ? node.children.map((field) => named(field, false)).join(" · ")
      : valueOf(node);
  }
  // Only a single top-level description can stand in for the invocation. Repeated
  // values are kept in the details because the heading can't identify their keys.
  const descriptions: unknown[] = [];
  const matches: number[] = [];
  const lines = root.children.map((field, index) => {
    if (field.type !== "property") return itemOf(field);
    const [key, value] = field.children ?? [];
    if (key?.value === "description") descriptions.push(value?.value);
    if (subject && value?.value === subject && !subject.includes("\n")) matches.push(index);
    return named(field, true);
  });
  const description = descriptions.length === 1 ? descriptions[0] : undefined;
  const match = matches.length === 1 ? matches[0] : undefined;
  return {
    kind: "text",
    text: lines.join("\n"),
    source,
    details:
      match === undefined ? undefined : lines.filter((_, index) => index !== match).join("\n"),
    description: typeof description === "string" ? description.trim() : undefined,
  };
}
