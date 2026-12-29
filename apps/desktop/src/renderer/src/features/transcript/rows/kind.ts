import { CONTENT_LENGTH_PAYLOAD_KEY } from "@ai-sidekicks/contracts/event/declared-variants";
import type { PlanMessage } from "@ai-sidekicks/contracts/run/queue";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";
import { USER_MESSAGE_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/operations";

import { projectedPayload, readWireCount } from "#renderer/store/session/events/wire-payload.js";
import type { GlyphName } from "#renderer/styles/glyphs.js";
import type { ToolLabel } from "#renderer/lib/tool-labels.js";
import { type ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";

/**
 * Every kind of card a transcript row can take. Closed.
 *
 * The union derives from the tuple so a kind cannot be added to one without the other.
 */
export const TRANSCRIPT_ROW_KINDS = [
  "user-message",
  "agent-message",
  "thinking",
  "tool-call",
  "workflow",
  "question",
  "plan",
] as const;

/** One row kind. Derived from the enumeration, never restated. */
export type TranscriptRowKind = (typeof TRANSCRIPT_ROW_KINDS)[number];

/** What one row kind supplies: the icon and the label. */
export interface RowKindDescriptor {
  readonly kind: TranscriptRowKind;
  /** The row kind's icon, or `undefined` where the row carries no mark (the user's message). */
  readonly glyph: GlyphName | undefined;
  /** The row kind's name, for the kind label when the row carries no wire-true label. */
  readonly label: string;
}

/** A row kind's descriptor, with the icon typed present for every kind but the user's message. */
type DescriptorOf<TKind extends TranscriptRowKind> = RowKindDescriptor & {
  readonly kind: TKind;
  readonly glyph: TKind extends "user-message" ? undefined : GlyphName;
};

/** Total over `TranscriptRowKind` by construction: a new kind fails to compile until described. */
const DESCRIPTORS_BY_ROW_KIND: { readonly [TKind in TranscriptRowKind]: DescriptorOf<TKind> } = {
  "user-message": {
    kind: "user-message",
    glyph: undefined,
    label: "Message",
  },
  "agent-message": {
    kind: "agent-message",
    glyph: "agent",
    label: "Reply",
  },
  thinking: {
    kind: "thinking",
    glyph: "brain",
    label: "Reasoning",
  },
  plan: { kind: "plan", glyph: "agent", label: "Plan" },
  question: { kind: "question", glyph: "agent", label: "Question" },
  workflow: { kind: "workflow", glyph: "workflow", label: "Workflow" },
  "tool-call": {
    kind: "tool-call",
    glyph: "run",
    label: "Tool",
  },
};

const TOOL_CALL_FAILED_EVENT_TYPE = "agent.toolCall.failed" satisfies SessionEventType;

// An exact type keeps a new tool-call event from silently becoming a transcript row.
const ROW_KIND_BY_EVENT_TYPE: ReadonlyMap<string, TranscriptRowKind> = new Map([
  [USER_MESSAGE_EVENT_TYPE, "user-message"],
  ["plan.proposed", "plan"],
  ["agent.message.sent", "agent-message"],
  ["agent.thinking.updated", "thinking"],
  [TOOL_CALL_OPENING_EVENT_TYPE, "tool-call"],
  ["agent.command.ended", "tool-call"],
  ["agent.toolCall.completed", "tool-call"],
  [TOOL_CALL_FAILED_EVENT_TYPE, "tool-call"],
] satisfies readonly (readonly [SessionEventType, TranscriptRowKind])[]);

/**
 * The kind this row belongs to, or `undefined` for a type this table does not name.
 *
 * Events with no card are left to the rest of the feed.
 */
export function classifyTranscriptRow(row: ProjectedTranscriptRow): RowKindDescriptor | undefined {
  if (row.isChildBody) return undefined;
  if (row.type === USER_MESSAGE_EVENT_TYPE) {
    const message = projectedPayload(row)["planMessage"] as PlanMessage | undefined;
    if (message?.kind === "build") return undefined;
  }
  if (row.type === "question.asked" && projectedPayload(row)["isAgentWaiting"] === false)
    return DESCRIPTORS_BY_ROW_KIND.question;
  if (row.hasSessionOpening || row.hasToolOpening || row.dispatchChildRunId !== undefined)
    return undefined;
  if (row.sessionTool !== undefined) return DESCRIPTORS_BY_ROW_KIND["tool-call"];
  if (row.workflow !== undefined) return DESCRIPTORS_BY_ROW_KIND.workflow;
  const kind = ROW_KIND_BY_EVENT_TYPE.get(row.type);
  return kind === undefined ? undefined : DESCRIPTORS_BY_ROW_KIND[kind];
}

/** Whether the arriving event contributes to a reply in the conversation. */
export function isReplyBodyEvent(kind: string): boolean {
  return ROW_KIND_BY_EVENT_TYPE.get(kind) === "agent-message";
}

/** Whether the event owns a tool input or result, even when another row draws it. */
export function isToolBodyEvent(kind: string): boolean {
  return ROW_KIND_BY_EVENT_TYPE.get(kind) === "tool-call";
}

/** The descriptor for a row kind named directly, for a caller that already has one. */
export function describeRowKind<TKind extends TranscriptRowKind>(kind: TKind): DescriptorOf<TKind> {
  return DESCRIPTORS_BY_ROW_KIND[kind];
}

/**
 * Whether a row is a call with a body under it, so it folds on its own row: a tool row whose
 * payload counts a body, or whose output is streaming in now. A call with neither draws no
 * chevron, because nothing would open.
 */
export function isFoldableCall(row: ProjectedTranscriptRow, hasLiveText: boolean): boolean {
  if (classifyTranscriptRow(row)?.kind !== "tool-call") {
    return false;
  }
  return row.sessionTool !== undefined || hasLiveText || hasToolBody(row);
}

/** Whether the service recorded a body for this tool activity. */
export function hasToolBody(row: ProjectedTranscriptRow): boolean {
  const { content, toolResult } = row;
  if ((toolResult?.payload?.omittedPatches ?? row.omittedPatches)?.length) return true;
  if (content?.status === "available") return content.body.length > 0;
  if (
    content?.status === "large" ||
    (content?.status === "unavailable" && content.reason !== "absent")
  )
    return true;
  if (toolResult) return (toolResult.payload?.contentLength ?? 0) > 0;
  return (readWireCount(projectedPayload(row), CONTENT_LENGTH_PAYLOAD_KEY) ?? 0) > 0;
}

/** The tool's icon and color are shared by its row and the group's count. */
export function toolMark({ word, server, family }: ToolLabel): {
  readonly glyph: GlyphName;
  readonly color: string;
} {
  switch (family) {
    case "session":
      return { glyph: "sessions", color: "var(--meridian-tool-hue-browser)" };
    case "browser":
      return { glyph: "browser", color: "var(--meridian-tool-hue-browser)" };
    case "workflow":
      return { glyph: "workflow", color: "var(--meridian-tool-hue-workflow)" };
    case undefined:
      break;
  }
  switch (server === undefined ? word : undefined) {
    case "Read":
    case "ViewImage":
      return { glyph: "eye", color: "var(--meridian-tool-hue-read)" };
    case "Edit":
    case "Write":
    case "Delete":
    case "GenerateImage":
      return { glyph: "pencil", color: "var(--meridian-tool-hue-edit)" };
    case "Command":
      return { glyph: "terminal", color: "var(--meridian-tool-hue-command)" };
    case "ListFiles":
      return { glyph: "checklist", color: "var(--meridian-tool-hue-search)" };
    case "Search":
      return { glyph: "search", color: "var(--meridian-tool-hue-search)" };
    case "WebFetch":
    case "WebSearch":
      return { glyph: "globe", color: "var(--meridian-tool-hue-search)" };
    default:
      return { glyph: "plug", color: "var(--meridian-text-muted)" };
  }
}
