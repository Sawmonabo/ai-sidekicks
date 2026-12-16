import type { WorkflowTriggerNode } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";

import { isGlyphName, type GlyphName } from "#renderer/styles/glyphs.js";
import { measureWireFigureWidth } from "./wire-figure-width.js";

/** Resolve exactly the node implementation the workflow saved. */
export function kindOf(
  kinds: readonly WorkflowNodeKindSpec[],
  node: WorkflowTriggerNode,
): WorkflowNodeKindSpec | undefined {
  return kinds.find((kind) => kind.kind === node.kind && kind.version === node.kindVersion);
}

/** The catalog's icon in the app's glyph set, with the workflow glyph for an unavailable kind. */
export function workflowKindGlyph(kind: WorkflowNodeKindSpec | undefined): GlyphName {
  if (kind?.category === "agent") return "agent";
  const icon = kind?.icon;
  switch (icon) {
    case "git-branch":
    case "split":
      return "worktree";
    case "variable":
      return "pencil";
    case "merge":
      return "repo";
    case "repeat":
      return "rewind";
    case "octagon-x":
      return "stop";
    case "bot":
      return "agent";
    case "code":
      return "terminal";
    case "folder":
      return "workspace";
    case "git":
      return "repo";
    case "message":
    case "message-square":
      return "transcript";
    case "list":
      return "checklist";
    case "triangle-alert":
      return "alert";
    case "webhook":
      return "plug";
    default:
      return icon !== undefined && isGlyphName(icon) ? icon : "workflow";
  }
}

/** The ranker's columns hold the same labels the canvas actually draws. */
export function workflowKindWidths(kinds: readonly WorkflowNodeKindSpec[]): Record<string, number> {
  return Object.fromEntries(
    kinds.map((kind) => [kind.kind, measureWireFigureWidth(kind.displayName)]),
  );
}
