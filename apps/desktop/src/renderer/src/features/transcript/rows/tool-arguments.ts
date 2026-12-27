import { parseTree, type Node, type ParseError } from "jsonc-parser";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { holdsToolInput, isSessionTool } from "./tool-heading.js";

/** Each value on its own line, or a large input awaiting the person's press. */
export type ToolArguments =
  | { readonly kind: "text"; readonly text: string }
  | { readonly kind: "large"; readonly contentLength: number };

/** The invocation stays on the opening event when a result replaces the row's body. */
export function toolArguments(row: ProjectedTranscriptRow): ToolArguments | undefined {
  if (isSessionTool(row)) return undefined;
  if (row.editedAction !== undefined) return { kind: "text", text: row.editedAction };
  const source = holdsToolInput(row) ? row.content : row.toolResult?.arguments;
  if (source?.status === "large") {
    return { kind: "large", contentLength: source.contentLength };
  }
  if (source?.status !== "available" || source.body.length === 0) return undefined;
  const text = argumentLines(source.body.slice(0));
  return text.length ? { kind: "text", text } : undefined;
}

/** The subject already carries a short, literal invocation. */
export function argumentBody(
  input: ToolArguments | undefined,
  subject: string | undefined,
): string {
  if (input?.kind !== "text") return "";
  return input.text === subject && !input.text.includes("\n") ? "" : input.text;
}

// A command, path or prompt can be plain text. Use the syntax tree for structured
// calls so a repeated field or a long number keeps its original spelling.
function argumentLines(source: string): string {
  if (!/^\s*(?:\[|\{)/u.test(source)) return source;
  const errors: ParseError[] = [];
  let root: Node | undefined;
  try {
    root = parseTree(source, errors, { disallowComments: true });
  } catch (error) {
    // Arbitrarily deep provider data may exceed the parser's stack.
    if (error instanceof RangeError) return source;
    throw error;
  }
  if (!root || errors.length || !root.children) return source;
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
  return root.children
    .map((field) => (field.type === "property" ? named(field, true) : itemOf(field)))
    .join("\n");
}
