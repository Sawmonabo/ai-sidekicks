import {
  AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT,
  AGENT_PROVIDER_BINDING_CHANGED_EVENT,
  type AgentProviderBindingChangeFailedPayload,
} from "@ai-sidekicks/contracts/agent/provider-binding";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import type { SessionContextCompactedPayload } from "@ai-sidekicks/contracts/event/usage";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type {
  AgentRunRecoveryStepsAddedPayload,
  ProcessExit,
} from "@ai-sidekicks/contracts/run/control";
import type {
  AgentRunFailedPayload,
  AgentTurnInterruptedPayload,
} from "@ai-sidekicks/contracts/run/events";
import type {
  AgentRunStepLimitReachedPayload,
  AgentRunTokenLimitReachedPayload,
  SessionSpendLimitReachedPayload,
  SessionNoticePostedPayload,
} from "@ai-sidekicks/contracts/session/controls/events";
import type { SessionCreatedPayload } from "@ai-sidekicks/contracts/session/events";
import type { SessionRestoreCompletedPayload } from "@ai-sidekicks/contracts/session/restore";
import type { FilePathRef } from "#shared/preload-api.js";
import { processEndWords, type ProcessEnd } from "#shared/signal-words.js";

import { quantity } from "#renderer/components/RestorePrompt/preview.js";
import {
  formatCompactCount,
  formatCount,
  formatUsdMicros,
  formatWholeDuration,
} from "#renderer/lib/wire/figures.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { providerNameOf, providerSectionOf } from "#renderer/store/providers/name.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { readRestoreResult } from "../restore-result-reading.js";
import { settingsIgnoredWords, homeRelativePath, type SettingsFilePlaces } from "./settings.js";

/** The row type the window assigns to a failed send, which has no event in the service log. */
export const SEND_FAILED_ROW_TYPE = "send-failed";

/** What the transcript knows about the agent whose conversation it shows. */
export interface SystemMessageContext {
  readonly agentId: string | undefined;
  readonly providers: readonly ProviderSection[];
  readonly places: SettingsFilePlaces | undefined;
}

/** The words and actions of a single system message. */
export interface SystemMessageContent {
  readonly label: string;
  readonly parent?: string;
  readonly limit?:
    | { readonly kind: "steps"; readonly event: AgentRunStepLimitReachedPayload }
    | { readonly kind: "spend" | "tokens"; readonly sessionId: string };
  readonly detail?: string;
  readonly lastLines?: string;
  readonly summary?: string | undefined;
  readonly file?: { readonly ref: FilePathRef; readonly line: number | undefined };
}

/** The types of system messages a transcript can show. */
export type SystemMessageKind =
  | "workflow-command"
  | "forked-from"
  | "provider-switch"
  | "provider-switch-failed"
  | "compaction"
  | "restore"
  | "step-limit"
  | "spend-limit"
  | "token-limit"
  | "spend-interrupted"
  | "voice-started"
  | "voice-ended"
  | "steps-added"
  | "turn-ended"
  | "provider-restarted"
  | "provider-crash-loop"
  | "settings-ignored"
  | "worktree-rebuilt"
  | "captures-left-behind"
  | typeof SEND_FAILED_ROW_TYPE;

/** Each binding names either an event type or one kind of session notice. */
interface SystemMessageBinding {
  readonly wireType?: SessionEventType;
  readonly noticeKind?: SessionNoticePostedPayload["kind"];
  readonly tone?: "caution" | "quiet";
  readonly read: (
    row: ProjectedTranscriptRow,
    context: SystemMessageContext,
  ) => SystemMessageContent | undefined;
}

/** Every event or notice the transcript presents as a system message. */
export const SYSTEM_MESSAGE_BINDINGS: Readonly<Record<SystemMessageKind, SystemMessageBinding>> = {
  "forked-from": {
    wireType: "session.created",
    read: (row) => {
      const { parent } = row.payload as unknown as SessionCreatedPayload;
      return parent === undefined
        ? undefined
        : { label: `Forked from ${parent.title}`, parent: parent.sessionId };
    },
  },
  "provider-switch": {
    wireType: AGENT_PROVIDER_BINDING_CHANGED_EVENT,
    read: () => ({ label: "Provider switched" }),
  },
  "provider-switch-failed": {
    wireType: AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT,
    tone: "caution",
    read: (row, context) => {
      const failed = row.payload as unknown as AgentProviderBindingChangeFailedPayload;
      const provider = failed.attempted.providerName ?? failed.from.providerName;
      return { label: `Switch to ${providerNameOf(context.providers, provider)} failed` };
    },
  },
  compaction: {
    wireType: "session.context.compacted",
    read: (row) => ({
      label: "Context compacted",
      summary: (row.payload as unknown as SessionContextCompactedPayload).summary,
    }),
  },
  restore: {
    wireType: "session.restore.completed",
    read: (row) => {
      const label = readRestoreResult(row.payload as unknown as SessionRestoreCompletedPayload);
      return label === undefined ? undefined : { label };
    },
  },
  "step-limit": {
    wireType: "agent.run.stepLimit.reached",
    tone: "quiet",
    read: (row) => {
      const event = row.payload as unknown as AgentRunStepLimitReachedPayload;
      return {
        label: `Step limit reached · ${formatCount(event.count)}`,
        limit: { kind: "steps", event },
      };
    },
  },
  "spend-limit": {
    wireType: "session.spendLimit.reached",
    tone: "quiet",
    read: (row) => {
      const { spendLimitUsdMicros, sessionId } =
        row.payload as unknown as SessionSpendLimitReachedPayload;
      return {
        label: `Spend limit reached · ${formatUsdMicros(spendLimitUsdMicros)}`,
        limit: { kind: "spend", sessionId },
      };
    },
  },
  "spend-interrupted": {
    wireType: "agent.turn.interrupted",
    tone: "quiet",
    read: (row) => {
      const { cause } = row.payload as unknown as AgentTurnInterruptedPayload;
      return cause === "spendLimit" ? { label: "Stopped at the spend limit" } : undefined;
    },
  },
  "token-limit": {
    wireType: "agent.run.tokenLimit.reached",
    tone: "quiet",
    read: (row) => {
      const { tokenLimit, sessionId } = row.payload as unknown as AgentRunTokenLimitReachedPayload;
      return {
        label: `Token limit reached · ${formatCompactCount(tokenLimit)}`,
        limit: { kind: "tokens", sessionId },
      };
    },
  },
  "voice-started": {
    noticeKind: "voiceStarted",
    read: (row) => {
      const { mode } = row.payload as unknown as Notice<"voiceStarted">;
      return { label: `Voice started · ${mode} Space to talk` };
    },
  },
  "voice-ended": { noticeKind: "voiceEnded", read: () => ({ label: "Voice ended" }) },
  "steps-added": {
    wireType: "agent.run.recoverySteps.added",
    read: (row, context) => {
      const { provider, count } = row.payload as unknown as AgentRunRecoveryStepsAddedPayload;
      return {
        label: `Added ${quantity(count, "step")} from ${providerNameOf(context.providers, provider)}'s record after the restart`,
      };
    },
  },
  "turn-ended": {
    wireType: "agent.run.failed",
    tone: "caution",
    read: (row, context) => {
      const { processExit, provider } = row.payload as unknown as AgentRunFailedPayload;
      if (processExit === undefined || provider === undefined) {
        return undefined;
      }
      return {
        label: "Turn ended",
        detail: endDetail(providerNameOf(context.providers, provider), processExit),
        ...(processExit.outputTail === "" ? {} : { lastLines: processExit.outputTail }),
      };
    },
  },
  "provider-restarted": {
    noticeKind: "providerRestarted",
    read: (row, context) => {
      const notice = row.payload as unknown as Notice<"providerRestarted">;
      const name = providerNameOf(context.providers, notice.provider);
      return { label: "Restarted", detail: `${name} is back` };
    },
  },
  "provider-crash-loop": {
    noticeKind: "providerCrashLoop",
    tone: "caution",
    read: (row, context) => {
      const notice = row.payload as unknown as Notice<"providerCrashLoop">;
      const name = providerNameOf(context.providers, notice.provider);
      return { label: "Not restarted", detail: endDetail(name, notice) };
    },
  },
  "settings-ignored": {
    noticeKind: "settingsIgnored",
    tone: "quiet",
    read: (row, context) => {
      const notice = row.payload as unknown as Notice<"settingsIgnored">;
      if (notice.agentId !== context.agentId) {
        return undefined;
      }
      const provider = providerSectionOf(context.providers, notice.provider);
      const ref = notice.file === undefined ? undefined : row.fileRefs?.[notice.file];
      return {
        label: settingsIgnoredWords(notice, provider, context.places),
        ...(ref === undefined ? {} : { file: { ref, line: notice.line } }),
      };
    },
  },
  "worktree-rebuilt": {
    noticeKind: "worktreeRebuilt",
    tone: "quiet",
    read: (row) => {
      const notice = row.payload as unknown as Notice<"worktreeRebuilt">;
      return { label: `Worktree rebuilt from ${notice.branch}` };
    },
  },
  "workflow-command": {
    noticeKind: "workflowCommand",
    tone: "quiet",
    read: (row) => {
      const notice = row.payload as unknown as Notice<"workflowCommand">;
      return { label: notice.message };
    },
  },
  "captures-left-behind": {
    noticeKind: "capturesLeftBehind",
    tone: "quiet",
    read: (row, context) => {
      const notice = row.payload as unknown as Notice<"capturesLeftBehind">;
      const folder = homeRelativePath(notice.path, context.places?.homeFolder);
      return { label: `Earlier undo points left in ${folder}` };
    },
  },
  [SEND_FAILED_ROW_TYPE]: {
    tone: "caution",
    read: (row) => {
      const label = readWireString(projectedPayload(row)["label"]);
      return label === undefined ? undefined : { label };
    },
  },
};

type Notice<Kind extends SessionNoticePostedPayload["kind"]> = Extract<
  SessionNoticePostedPayload,
  { kind: Kind }
>;

function endDetail(name: string, end: ProcessExit | Notice<"providerCrashLoop">): string {
  let cause: ProcessEnd;
  if (end.exitCode !== undefined) {
    cause = { kind: "exitCode", exitCode: end.exitCode };
  } else if (end.signal !== undefined) {
    cause = { kind: "signal", signal: end.signal };
  } else if (end.silentSeconds !== undefined) {
    cause = {
      kind: "silence",
      silentFor: formatWholeDuration(end.silentSeconds / 60, "minute"),
    };
  } else if (end.startFailure !== undefined) {
    const firstLine = end.startFailure.split(/\r?\n/, 1)[0] ?? "";
    return `${name} could not start · ${firstLine}`;
  } else {
    return name;
  }
  return processEndWords(name, cause).join(" · ");
}
