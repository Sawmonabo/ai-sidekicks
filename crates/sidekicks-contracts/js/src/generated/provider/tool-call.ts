// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// One tool call as its provider names it: the id its activity rows, approvals and child runs share, and what the call does and to what, which a standing rule names by its kind.

/**
 * A provider's id of one tool call.
 */
export type ToolCallId = string & { readonly __brand: "ToolCallId" };
/**
 * What a tool call does, without its subject: run a command, send input to the running command
 * the call names, change files, read one file or folder, search for a pattern, reach a host, or
 * call a tool none of those covers. A standing rule names the kind it covers, spelled as here.
 */
export type ToolCallActionKind =
  | "command"
  | "commandInput"
  | "fileChange"
  | "fileRead"
  | "search"
  | "network"
  | "tool";

/**
 * What one tool call does and to what, read by its provider's driver from the call's own input:
 * the command line, the input, a file's path, the pattern or query, the host, or the tool's own
 * name for the open kind.
 */
export interface ToolCallAction {
  /**
   * What it does.
   */
  kind: ToolCallActionKind;
  /**
   * What it does it to, cut to the field's cap; absent while the provider has not named it,
   * as a search whose query the provider names only when the call ends.
   */
  subject?: string;
  /**
   * A file's first line, when named by the provider.
   */
  line?: number;
  /**
   * A one-based column on that line.
   */
  column?: number;
}

export {
  validateToolCallAction,
  validateToolCallActionKind,
  validateToolCallId,
} from "../checks/provider/tool-call.js";
