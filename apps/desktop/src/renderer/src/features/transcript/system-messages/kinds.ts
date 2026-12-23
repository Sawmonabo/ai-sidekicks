import type { PlanHandOffCompletedPayload } from "@ai-sidekicks/contracts/plan";
import type { WorktreeId } from "@ai-sidekicks/contracts/worktree/lifecycle";
import type { SessionSweptToCheckoutPayload } from "@ai-sidekicks/contracts/worktree/events";
import type { SessionExchangeEndedPayload } from "@ai-sidekicks/contracts/session/messaging";
import {
  AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT,
  AGENT_PROVIDER_BINDING_CHANGED_EVENT,
  type AgentProviderBindingChangeFailedPayload,
} from "@ai-sidekicks/contracts/agent/provider-binding";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import type {
  AgentTurnReroutedPayload,
  SessionContextCompactedPayload,
} from "@ai-sidekicks/contracts/event/usage";
import type {
  ProviderPlaceRequest,
  ProviderSection,
} from "@ai-sidekicks/contracts/provider/settings";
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
  ApprovalReviewerFlaggedPayload,
  SessionNoticePostedPayload,
  SessionSideQuestionAnsweredPayload,
} from "@ai-sidekicks/contracts/session/controls/events";
import type {
  SessionGoalClearedPayload,
  SessionGoalUpdatedPayload,
} from "@ai-sidekicks/contracts/session/goal";
import type { SessionCreatedPayload } from "@ai-sidekicks/contracts/session/events";
import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import type { SessionRestoreCompletedPayload } from "@ai-sidekicks/contracts/session/restore";
import type { FilePathRef } from "#shared/preload-api.js";
import { processEndWords, type ProcessEnd } from "#shared/signal-words.js";

import { LEVEL_WORDS } from "#renderer/components/LeadControls/levels.js";
import { quantity } from "#renderer/components/RestorePrompt/preview.js";
import {
  formatByteQuantity,
  formatCompactCount,
  formatCount,
  formatUsdMicros,
  formatWholeDuration,
} from "#renderer/lib/wire/figures.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { providerNameOf, providerSectionOf } from "#renderer/store/providers/name.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { blockedByHookLine } from "../queue/waiting-rows.js";
import { gitSystemMessage } from "./git.js";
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
  readonly sweptFrom?: WorktreeId;
  readonly label: string;
  readonly command?: ProviderPlaceRequest;
  readonly parent?: string;
  readonly freshSessionId?: string;
  readonly limit?:
    | { readonly kind: "steps"; readonly event: AgentRunStepLimitReachedPayload }
    | { readonly kind: "spend" | "tokens"; readonly sessionId: string };
  readonly aside?: SessionSideQuestionAnsweredPayload & { readonly anchorCursor: EventCursor };
  readonly commit?: {
    readonly shortId: string;
    readonly commitId: string;
    readonly subject: string;
  };
  readonly detail?: string;
  readonly lastLines?: string;
  readonly summary?: string | undefined;
  readonly file?: { readonly ref: FilePathRef; readonly line: number | undefined };
}

/** The types of system messages a transcript can show. */
export type SystemMessageKind =
  | "plan-accepted"
  | "plan-handed-off"
  | "workflow-command"
  | "forked-from"
  | "provider-switch"
  | "provider-switch-failed"
  | "compaction"
  | "restore"
  | "step-limit"
  | "spend-limit"
  | "token-limit"
  | "tool-memory-cap-reached"
  | "tool-memory-cap-unavailable"
  | "exchange-ended"
  | "spend-interrupted"
  | "voice-started"
  | "voice-ended"
  | "git"
  | "side-question"
  | "goal-updated"
  | "goal-cleared"
  | "goal-not-met"
  | "goal-check-unfinished"
  | "conversation-reloaded"
  | "review-started"
  | "review-finished"
  | "reviewer-flagged"
  | "model-switched"
  | "fast-output-unavailable"
  | "level-unavailable"
  | "steered-words-blocked"
  | "chromium-fetching"
  | "steps-added"
  | "turn-ended"
  | "distribution-removed"
  | "distribution-restart-failed"
  | "wsl-not-answering"
  | "provider-missing"
  | "provider-restarted"
  | "provider-crash-loop"
  | "settings-ignored"
  | "swept-to-checkout"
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
  "plan-accepted": {
    wireType: "plan.accepted",
    read: () => ({ label: "Plan accepted" }),
  },
  "plan-handed-off": {
    wireType: "plan.handOff.completed",
    read: (row) => ({
      label: "Plan handed to a fresh session",
      freshSessionId: (row.payload as unknown as PlanHandOffCompletedPayload).freshSessionId,
    }),
  },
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
  "exchange-ended": {
    wireType: "session.exchange.ended",
    tone: "quiet",
    read: (row) => {
      const { peerName, undeliveredMessageCount: count } =
        row.payload as unknown as SessionExchangeEndedPayload;
      const lost =
        count === 0
          ? ""
          : ` · ${formatCount(count)} ${count === 1 ? "message" : "messages"} not delivered`;
      return { label: `Turn interrupted · exchange with ${peerName} ended${lost}` };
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
  "tool-memory-cap-reached": {
    noticeKind: "toolMemoryCapReached",
    tone: "caution",
    read: (row) => {
      const { command, capBytes } = row.payload as unknown as Notice<"toolMemoryCapReached">;
      return {
        label: `Stopped at the ${formatByteQuantity(capBytes).text} memory cap · ${command}`,
      };
    },
  },
  "tool-memory-cap-unavailable": {
    noticeKind: "toolMemoryCapUnavailable",
    tone: "caution",
    read: (row) => {
      const { command, capBytes } = row.payload as unknown as Notice<"toolMemoryCapUnavailable">;
      return {
        label: `Couldn’t apply the ${formatByteQuantity(capBytes).text} memory cap · ${command}`,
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
  git: { wireType: "git.settled", read: gitSystemMessage },
  "side-question": {
    wireType: "session.sideQuestion.answered",
    tone: "quiet",
    read: (row) => ({
      label: "Side question · not in this conversation",
      aside: {
        ...(row.payload as unknown as SessionSideQuestionAnsweredPayload),
        anchorCursor: row.cursor,
      },
    }),
  },
  "goal-updated": {
    wireType: "session.goal.updated",
    read: (row, context) => {
      const goal = row.payload as unknown as SessionGoalUpdatedPayload;
      if (goal.agentId !== context.agentId) return undefined;
      switch (goal.status) {
        case "active":
          return { label: goal.replaced ? "Goal updated" : "Goal set" };
        case "paused":
          return { label: "Goal paused" };
        case "blocked":
          return { label: "Goal blocked" };
        case "budgetLimited":
          return { label: "Goal stopped · budget limit reached" };
        case "usageLimited":
          return { label: "Goal stopped · usage limit reached" };
        case "complete":
          return { label: "Goal completed" };
        case "impossible":
          return { label: "Goal impossible", detail: goal.reason! };
      }
    },
  },
  "goal-cleared": {
    wireType: "session.goal.cleared",
    read: (row, context) => {
      const { agentId } = row.payload as unknown as SessionGoalClearedPayload;
      return agentId === context.agentId ? { label: "Goal cleared" } : undefined;
    },
  },
  "goal-not-met": {
    noticeKind: "goalNotMet",
    read: (row, context) =>
      projectedPayload(row)["agentId"] === context.agentId
        ? { label: "Goal not met · still active" }
        : undefined,
  },
  "goal-check-unfinished": {
    noticeKind: "goalCheckUnfinished",
    read: (row, context) =>
      projectedPayload(row)["agentId"] === context.agentId
        ? { label: "Goal check did not finish · still active" }
        : undefined,
  },
  "conversation-reloaded": {
    noticeKind: "conversationReloaded",
    tone: "quiet",
    read: () => ({ label: "Sidekicks reloaded" }),
  },
  "review-started": {
    noticeKind: "reviewStarted",
    read: (row) => {
      const { target } = row.payload as unknown as Notice<"reviewStarted">;
      return { label: `Review started · ${target === "workingTree" ? "working tree" : target}` };
    },
  },
  "review-finished": {
    noticeKind: "reviewFinished",
    read: () => ({ label: "Review finished" }),
  },
  "reviewer-flagged": {
    wireType: "approval.reviewer.flagged",
    read: (row, context) => {
      const flag = row.payload as unknown as ApprovalReviewerFlaggedPayload;
      if (flag.agentId !== context.agentId) return undefined;
      const label = flag.signal === "reviewWarning" ? "Review warning" : "Review required";
      return { label, detail: flag.text };
    },
  },
  "model-switched": {
    wireType: "agent.turn.rerouted",
    read: (row, context) => {
      const move = row.payload as unknown as AgentTurnReroutedPayload;
      if (move.agentId !== undefined && move.agentId !== context.agentId) return undefined;
      const sentence = move.sentence ?? `${move.fromModel} to ${move.toModel}`;
      return {
        label: `Model switched · ${sentence}`,
        detail: move.explanation ?? rerouteReason(move),
      };
    },
  },
  "fast-output-unavailable": {
    noticeKind: "fastOutputUnavailable",
    read: (row) => {
      const { reason } = row.payload as unknown as Notice<"fastOutputUnavailable">;
      return {
        label: "Fast output is not available on this model · running at standard speed",
        ...(reason === undefined ? {} : { detail: reason }),
      };
    },
  },
  "level-unavailable": {
    noticeKind: "levelUnavailable",
    read: (row, context) => {
      const { provider, level } = row.payload as unknown as Notice<"levelUnavailable">;
      const name = providerNameOf(context.providers, provider);
      return {
        label:
          level === "sandboxed"
            ? `${name} could not start its sandbox · commands are blocked`
            : `${LEVEL_WORDS[level]} isn't available on this ${name} account`,
      };
    },
  },
  "steered-words-blocked": {
    noticeKind: "steeredWordsBlocked",
    read: (row) => {
      const { words } = row.payload as unknown as Notice<"steeredWordsBlocked">;
      return { label: blockedByHookLine(words) };
    },
  },
  "chromium-fetching": {
    noticeKind: "chromiumFetching",
    tone: "quiet",
    read: (row) => {
      const { version } = row.payload as unknown as Notice<"chromiumFetching">;
      return { label: `Fetching Chromium ${version}…` };
    },
  },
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
  "distribution-removed": {
    noticeKind: "distributionRemoved",
    tone: "caution",
    read: (row) => {
      const { distro } = row.payload as unknown as Notice<"distributionRemoved">;
      return { label: `${distro} is no longer on this computer, so this session cannot run.` };
    },
  },
  "distribution-restart-failed": {
    noticeKind: "distributionRestartFailed",
    tone: "caution",
    read: (row) => {
      const { distro, error } = row.payload as unknown as Notice<"distributionRestartFailed">;
      return {
        label: `${distro} stopped and could not start again. Restarting Windows usually brings it back.`,
        ...(error === undefined ? {} : { lastLines: error }),
      };
    },
  },
  "wsl-not-answering": {
    noticeKind: "wslNotAnswering",
    tone: "caution",
    read: () => ({ label: "WSL is not answering. Restarting Windows brings it back." }),
  },
  "provider-missing": {
    noticeKind: "providerMissing",
    tone: "caution",
    read: (row, context) => {
      const { provider, place } = row.payload as unknown as Notice<"providerMissing">;
      const where =
        place === undefined ? "" : place === "windows" ? " on Windows" : ` in ${place.distro}`;
      return {
        label: `${providerNameOf(context.providers, provider)} is not installed${where}.`,
        command: { provider, ...(place === undefined ? {} : { place }) },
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
  "swept-to-checkout": {
    wireType: "session.sweptToCheckout",
    tone: "quiet",
    read: (row) => {
      const { worktreeId } = row.payload as unknown as SessionSweptToCheckoutPayload;
      return { label: "Worktree removed · Moved back to the repo root", sweptFrom: worktreeId };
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

function rerouteReason({ cause, safetyCategory }: AgentTurnReroutedPayload): string {
  switch (cause) {
    case "safety":
      if (safetyCategory === "cyber") return "Safety check · cybersecurity";
      if (safetyCategory === "bio") return "Safety check · biology";
      return "Safety check";
    case "modelUnavailable":
      return "Model unavailable";
    case "modelBlocked":
      return "Model blocked";
    case "outOfCredits":
      return "Out of credits";
  }
}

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
