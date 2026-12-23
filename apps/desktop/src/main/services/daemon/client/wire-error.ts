// The addon's errors as the helper passes them on: every one is already in the wire's shape.

import type { Issue } from "@ai-sidekicks/contracts/jsonrpc/issue";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";

/** The addon's error, which is already in the wire's shape, kept to its code, message and data. */
export function wireErrorOf(error: unknown): JsonRpcError {
  const { code, message, data } = error as JsonRpcError;
  return data === undefined ? { code, message } : { code, message, data };
}

/** A refusal as main's log reads it: its message and each fault's place and rule. */
export function describeRefusal(refusal: JsonRpcError): string {
  const issues = refusal.data?.fields?.["issues"];
  return `${refusal.message}${Array.isArray(issues) ? describeIssues(issues as Issue[]) : ""}`;
}

/** Each fault's place and rule, after a colon, or nothing when there are none. */
export function describeIssues(issues: readonly Issue[]): string {
  const faults = issues.map((issue) => `${issue.path.join(".") || "(whole)"} ${issue.message}`);
  return faults.length === 0 ? "" : `: ${faults.join("; ")}`;
}
