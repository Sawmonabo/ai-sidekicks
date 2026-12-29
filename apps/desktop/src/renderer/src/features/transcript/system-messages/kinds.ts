import type { SessionConvertedPayload } from "@ai-sidekicks/contracts/session/convert";
import type { PlanHandOffCompletedPayload } from "@ai-sidekicks/contracts/plan";
import {
  CAPTURES_LEFT_BEHIND_LABEL,
  CHILDREN_INTERRUPTED_LABEL,
  CHILDREN_STOPPED_LABEL,
  CONVERTED_TO_PROJECT_LABEL,
  CONVERSATION_RELOADED_LABEL,
  CREATED_OFF_LABEL,
  FAST_OUTPUT_UNAVAILABLE_LABEL,
  OUTPUT_SPEED_CHANGED_LABEL,
  FORKED_FROM_LABEL,
  GOAL_BLOCKED_LABEL,
  GOAL_BUDGET_LABEL,
  GOAL_CHECK_UNFINISHED_LABEL,
  GOAL_CLEARED_LABEL,
  GOAL_COMPLETED_LABEL,
  GOAL_IMPOSSIBLE_LABEL,
  GOAL_NOT_MET_LABEL,
  GOAL_PAUSED_LABEL,
  GOAL_SET_LABEL,
  GOAL_UPDATED_LABEL,
  GOAL_USAGE_LABEL,
  MAIN_CHECKOUT_OPERATION_LABEL,
  MODEL_SWITCHED_LABEL,
  MOVED_TO_REPO_ROOT_LABEL,
  MOVED_TO_WORKTREE_LABEL,
  PROVIDER_CRASH_LOOP_LABEL,
  PROVIDER_RESTARTED_LABEL,
  REMOVED_LABEL,
  REVIEW_FINISHED_LABEL,
  REVIEW_REQUIRED_LABEL,
  REVIEW_STARTED_LABEL,
  REVIEW_WARNING_LABEL,
  SIDE_QUESTION_LABEL,
  SPEND_INTERRUPTION_LABEL,
  SPEND_LIMIT_LABEL,
  STEP_LIMIT_LABEL,
  SWEPT_TO_CHECKOUT_LABEL,
  TOKEN_LIMIT_LABEL,
  TURN_ENDED_LABEL,
  TURN_INTERRUPTED_LABEL,
  VOICE_ENDED_LABEL,
  WORKTREE_LABEL,
  WORKTREE_REBUILT_LABEL,
  WSL_NOT_ANSWERING_LABEL,
} from "@ai-sidekicks/contracts/transcript/search";
import { voiceHint } from "#renderer/lib/voice.js";
import type { WorkspaceLifecyclePayload } from "@ai-sidekicks/contracts/repo/mount";
import type {
  SessionSweptToCheckoutPayload,
  WorktreeBoundPayload,
  WorktreeRetiredPayload,
} from "@ai-sidekicks/contracts/worktree/events";
import type { SessionExchangeEndedPayload } from "@ai-sidekicks/contracts/session/messaging";
import {
  AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT,
  AGENT_PROVIDER_BINDING_CHANGED_EVENT,
} from "@ai-sidekicks/contracts/agent/provider-binding";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import type { AgentTurnReroutedPayload } from "@ai-sidekicks/contracts/event/usage";
import type {
  AgentRunRecoveryStepsAddedPayload,
  ProcessExit,
} from "@ai-sidekicks/contracts/run/control";
import type {
  AgentChildrenStoppedPayload,
  AgentInterventionFailedPayload,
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
import type { SessionRestoreCompletedPayload } from "@ai-sidekicks/contracts/session/restore";
import { processEndWords, type ProcessEnd } from "#shared/signal-words.js";

import { runningChildrenWords, runFailureWords } from "#renderer/lib/child-run-words.js";
import { knownRefusalCause } from "#renderer/lib/code-words.js";
import { LEVEL_WORDS } from "#renderer/components/LeadControls/levels.js";
import {
  formatByteQuantity,
  formatClockTime,
  formatCompactCount,
  formatCount,
  formatUsdMicros,
  formatWholeDuration,
  quantity,
} from "#renderer/lib/wire/figures.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import {
  historicalProviderName,
  providerNameOf,
  providerSectionOf,
} from "#renderer/store/providers/name.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import type {
  ProjectedTranscriptRow,
  StoredEntity,
} from "#renderer/store/session/entities/vocabulary.js";
import { blockedByHookLine } from "../queue/waiting-rows.js";
import { reviewerWords } from "../rows/tool-heading.js";
import { SEND_FAILED_ROW_TYPE, type SystemMessageContent } from "./content.js";
import { bindingChanged, bindingChangeFailed, type BindingMessageContext } from "./binding.js";
import { gitSystemMessage } from "./git.js";
import { providerCompaction, providerPrompt } from "./provider.js";
import { readRestoreResult } from "../restore-result-reading.js";
import { settingsIgnoredWords, homeRelativePath, type SettingsFilePlaces } from "./settings.js";

/** What the transcript knows about the agent whose conversation it shows. */
export interface SystemMessageContext extends BindingMessageContext {
  /** Native helpers own their run even when the provider shares the lead's agent id. */
  readonly childRunId?: string | undefined;
  /** An override may reach the live tail while its block is on a detached page. */
  readonly approvals?: Readonly<Record<string, StoredEntity>>;
  readonly interruptedTurns?: ReadonlyMap<string, number>;
  readonly lowerCredit?:
    | {
        readonly answer?: Notice<"lowerCreditModelAnswered"> | undefined;
        readonly row: string;
        readonly active: boolean;
        readonly pending: boolean;
        readonly dismissed: boolean | undefined;
      }
    | undefined;
  readonly usageRow?: string | undefined;
  readonly places: SettingsFilePlaces | undefined;
}

/** The types of system messages a transcript can show. */
export type SystemMessageKind =
  | "plan-accepted"
  | "plan-handed-off"
  | "workflow-command"
  | "forked-from"
  | "provider-switch"
  | "provider-switch-failed"
  | "provider-prompt"
  | "compaction"
  | "restore"
  | "step-limit"
  | "spend-limit"
  | "token-limit"
  | "tool-memory-cap-reached"
  | "tool-memory-cap-unavailable"
  | "exchange-ended"
  | "turn-interrupted"
  | "children-stopped"
  | "voice-started"
  | "voice-ended"
  | "git"
  | "request-updated"
  | "side-question"
  | "goal-updated"
  | "goal-cleared"
  | "goal-read"
  | "goal-not-met"
  | "goal-check-unfinished"
  | "conversation-reloaded"
  | "review-started"
  | "review-finished"
  | "reviewer-flagged"
  | "reviewer-denied"
  | "model-switched"
  | "lower-credit"
  | "usage-model-switched"
  | "usage-notice"
  | "output-speed-unavailable"
  | "level-unavailable"
  | "steered-words-blocked"
  | "chromium-fetching"
  | "steps-added"
  | "turn-ended"
  | "model-retry-failed"
  | "distribution-removed"
  | "distribution-restart-failed"
  | "wsl-not-answering"
  | "provider-missing"
  | "provider-restarted"
  | "provider-crash-loop"
  | "settings-ignored"
  | "converted"
  | "worktree-created"
  | "working-folder-moved"
  | "worktree-removed"
  | "swept-to-checkout"
  | "main-checkout-operation"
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

function interruptionLabel(rowId: string, context: SystemMessageContext): string {
  const live = context.interruptedTurns?.get(rowId);
  return live === undefined
    ? TURN_INTERRUPTED_LABEL
    : `${TURN_INTERRUPTED_LABEL} · ${runningChildrenWords(live)}`;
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
        : { label: `${FORKED_FROM_LABEL} ${parent.title}`, parent: parent.sessionId };
    },
  },
  "provider-switch": {
    wireType: AGENT_PROVIDER_BINDING_CHANGED_EVENT,
    read: bindingChanged,
  },
  "provider-switch-failed": {
    wireType: AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT,
    tone: "caution",
    read: bindingChangeFailed,
  },
  "provider-prompt": {
    wireType: "session.providerStatus.reported",
    tone: "quiet",
    read: providerPrompt,
  },
  compaction: {
    wireType: "session.context.compacted",
    read: providerCompaction,
  },
  restore: {
    wireType: "session.restore.completed",
    read: (row) => readRestoreResult(row.payload as unknown as SessionRestoreCompletedPayload),
  },
  "step-limit": {
    wireType: "agent.run.stepLimit.reached",
    tone: "quiet",
    read: (row) => {
      const event = row.payload as unknown as AgentRunStepLimitReachedPayload;
      return {
        label: `${STEP_LIMIT_LABEL} · ${formatCount(event.count)}`,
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
        label: `${SPEND_LIMIT_LABEL} · ${formatUsdMicros(spendLimitUsdMicros)}`,
        limit: { kind: "spend", sessionId },
      };
    },
  },
  "exchange-ended": {
    wireType: "session.exchange.ended",
    tone: "quiet",
    read: (row, context) => {
      const {
        peerName,
        runId,
        turnNumber,
        undeliveredMessageCount: count,
      } = row.payload as unknown as SessionExchangeEndedPayload;
      const lost =
        count === 0
          ? ""
          : ` · ${formatCount(count)} ${count === 1 ? "message" : "messages"} not delivered`;
      const lead =
        runId !== undefined && turnNumber !== undefined
          ? `${interruptionLabel(row.id, context)} · exchange`
          : "Exchange";
      return { label: `${lead} with ${peerName} ended${lost}` };
    },
  },
  "children-stopped": {
    wireType: "agent.children.stopped",
    tone: "quiet",
    read: (row) => {
      const { word, names } = row.payload as unknown as AgentChildrenStoppedPayload;
      return {
        label: word === "stopped" ? CHILDREN_STOPPED_LABEL : CHILDREN_INTERRUPTED_LABEL,
        ...(names.length === 0 ? {} : { detail: names.join(", ") }),
      };
    },
  },
  "turn-interrupted": {
    wireType: "agent.turn.interrupted",
    tone: "quiet",
    read: (row, context) => {
      const { cause, origin } = row.payload as unknown as AgentTurnInterruptedPayload;
      if (cause === "spendLimit") return { label: SPEND_INTERRUPTION_LABEL };
      return cause === undefined && origin === "provider"
        ? { label: interruptionLabel(row.id, context) }
        : undefined;
    },
  },
  "token-limit": {
    wireType: "agent.run.tokenLimit.reached",
    tone: "quiet",
    read: (row) => {
      const { tokenLimit, sessionId } = row.payload as unknown as AgentRunTokenLimitReachedPayload;
      return {
        label: `${TOKEN_LIMIT_LABEL} · ${formatCompactCount(tokenLimit)}`,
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
      const { mode, voiceKind } = row.payload as unknown as Notice<"voiceStarted">;
      return { label: voiceHint(voiceKind, mode) };
    },
  },
  "voice-ended": { noticeKind: "voiceEnded", read: () => ({ label: VOICE_ENDED_LABEL }) },
  git: { wireType: "git.settled", read: gitSystemMessage },
  "request-updated": {
    noticeKind: "requestUpdated",
    read: (row) => {
      const { summary, request } = row.payload as unknown as Notice<"requestUpdated">;
      return { label: summary, request };
    },
  },
  "side-question": {
    wireType: "session.sideQuestion.answered",
    tone: "quiet",
    read: (row) => ({
      label: SIDE_QUESTION_LABEL,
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
          return { label: goal.replaced ? GOAL_UPDATED_LABEL : GOAL_SET_LABEL };
        case "paused":
          return { label: GOAL_PAUSED_LABEL };
        case "blocked":
          return { label: GOAL_BLOCKED_LABEL };
        case "budgetLimited":
          return { label: GOAL_BUDGET_LABEL };
        case "usageLimited":
          return { label: GOAL_USAGE_LABEL };
        case "complete":
          return { label: GOAL_COMPLETED_LABEL };
        case "impossible":
          return { label: GOAL_IMPOSSIBLE_LABEL, detail: goal.reason! };
      }
    },
  },
  "goal-cleared": {
    wireType: "session.goal.cleared",
    read: (row, context) => {
      const { agentId } = row.payload as unknown as SessionGoalClearedPayload;
      return agentId === context.agentId ? { label: GOAL_CLEARED_LABEL } : undefined;
    },
  },
  "goal-read": {
    noticeKind: "goalRead",
    tone: "quiet",
    read: (row, context) => {
      const { agentId, output } = row.payload as unknown as Notice<"goalRead">;
      return agentId === context.agentId ? { label: output } : undefined;
    },
  },
  "goal-not-met": {
    noticeKind: "goalNotMet",
    read: (row, context) =>
      projectedPayload(row)["agentId"] === context.agentId
        ? { label: GOAL_NOT_MET_LABEL }
        : undefined,
  },
  "goal-check-unfinished": {
    noticeKind: "goalCheckUnfinished",
    read: (row, context) =>
      projectedPayload(row)["agentId"] === context.agentId
        ? { label: GOAL_CHECK_UNFINISHED_LABEL }
        : undefined,
  },
  "conversation-reloaded": {
    noticeKind: "conversationReloaded",
    tone: "quiet",
    read: () => ({ label: CONVERSATION_RELOADED_LABEL }),
  },
  "review-started": {
    noticeKind: "reviewStarted",
    read: (row) => {
      const { target } = row.payload as unknown as Notice<"reviewStarted">;
      return {
        label: `${REVIEW_STARTED_LABEL} · ${target === "workingTree" ? "working tree" : target}`,
      };
    },
  },
  "review-finished": {
    noticeKind: "reviewFinished",
    read: () => ({ label: REVIEW_FINISHED_LABEL }),
  },
  "reviewer-denied": {
    wireType: "approval.reviewer.denied",
    read: (row, context) => {
      const block = row.toolDecision?.kind === "blocked" ? row.toolDecision.blocks[0] : undefined;
      if (!block) return undefined;
      if (
        context.childRunId === undefined
          ? block.denial.agentId !== context.agentId
          : block.denial.runId !== context.childRunId
      )
        return undefined;
      return { label: reviewerWords(block), block };
    },
  },
  "reviewer-flagged": {
    wireType: "approval.reviewer.flagged",
    read: (row, context) => {
      const flag = row.payload as unknown as ApprovalReviewerFlaggedPayload;
      if (flag.agentId !== context.agentId) return undefined;
      const label = flag.signal === "reviewWarning" ? REVIEW_WARNING_LABEL : REVIEW_REQUIRED_LABEL;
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
        label: `${MODEL_SWITCHED_LABEL} · ${sentence}`,
        detail: move.explanation ?? rerouteReason(move),
      };
    },
  },
  "lower-credit": {
    noticeKind: "lowerCreditModelOffered",
    read: (row, context) => {
      const event = row.payload as unknown as Notice<"lowerCreditModelOffered">;
      const status = context.lowerCredit;
      const label = `Approaching rate limits · Switch to ${event.displayName} for lower credit usage?`;
      if (event.inheritedFromParent || status?.row !== row.id) return { label };
      const choice =
        status.answer?.sourceDigest === event.sourceDigest ? status.answer.choice : undefined;
      if (choice !== undefined) {
        const detail =
          choice === "switch"
            ? `Switched to ${event.displayName}`
            : choice === "never" && status.dismissed
              ? "Kept current model · Suggestions turned off"
              : "Kept current model";
        return {
          label,
          detail,
          ...(choice === "never" && status.dismissed === false
            ? { lowerCredit: { ...event, retryDismissal: true, applying: false } }
            : {}),
        };
      }
      if (status.dismissed !== false) return undefined;
      return {
        label,
        ...(status.active
          ? { lowerCredit: { ...event, retryDismissal: false, applying: status.pending } }
          : {}),
      };
    },
  },
  "usage-model-switched": {
    noticeKind: "usageModelSwitched",
    read: (row) => {
      const { switched } = row.payload as unknown as Notice<"usageModelSwitched">;
      const words = switched.restored
        ? `Automatically switched back to ${switched.displayName} because ordinary usage is available again.`
        : `Automatically switched to ${switched.displayName} due to usage limits.`;
      return { label: `${MODEL_SWITCHED_LABEL} · ${words}` };
    },
  },
  "usage-notice": {
    noticeKind: "usageNoticeChanged",
    read: (row, context) => {
      const event = row.payload as unknown as Notice<"usageNoticeChanged">;
      const { card, account, route } = event.notice;
      if (!card || (route && route.phase !== "temporary")) return undefined;
      const { locale } = context;
      const shown = (words: string) =>
        card.resetsAt && locale
          ? words.replaceAll("{time}", formatClockTime(card.resetsAt, locale, "minute"))
          : words;
      const active =
        !event.inheritedFromParent &&
        context.usageRow === row.id &&
        context.accounts?.some(
          (login) =>
            login.accountId === account.accountId &&
            login.credentialGeneration === account.credentialGeneration,
        );
      return {
        label: shown(card.title),
        ...(card.description ? { detail: shown(card.description) } : {}),
        ...(active ? { usage: event } : {}),
      };
    },
  },
  "output-speed-unavailable": {
    noticeKind: "outputSpeedUnavailable",
    read: (row) => {
      const { requested, declared, reason } =
        row.payload as unknown as Notice<"outputSpeedUnavailable">;
      return {
        label:
          requested.kind === "fast" && declared.kind === "standard"
            ? FAST_OUTPUT_UNAVAILABLE_LABEL
            : `${OUTPUT_SPEED_CHANGED_LABEL} · ${requested.name} → ${declared.name}`,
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
      const { provider, count, terminal } =
        row.payload as unknown as AgentRunRecoveryStepsAddedPayload;
      if (terminal !== undefined) {
        const detail = [
          [terminal.input, "input token"],
          [terminal.output, "output token"],
          [terminal.cacheRead, "cache read token"],
          [terminal.cacheWrite, "cache write token"],
        ] as const;
        const counts = detail.flatMap(([value, axis]) =>
          value === undefined ? [] : [quantity(value, axis)],
        );
        return {
          label: `Added ${quantity(count, "turn")} from the terminal`,
          ...(counts.length === 0 ? {} : { detail: counts.join(" · ") }),
        };
      }
      return {
        label: `Added ${quantity(count, "step")} from ${providerNameOf(context.providers, provider)}'s record after the restart`,
      };
    },
  },
  "model-retry-failed": {
    wireType: "agent.intervention.failed",
    tone: "caution",
    read: (row, context) => {
      const { type, failureReason } = row.payload as unknown as AgentInterventionFailedPayload;
      if (type !== "fasterModelRetry" || context.childRunId !== undefined) return undefined;
      return {
        label: `Failed to retry with a faster model: ${knownRefusalCause(failureReason) ?? failureReason}`,
      };
    },
  },
  "turn-ended": {
    wireType: "agent.run.failed",
    tone: "caution",
    read: (row, context) => {
      const { processExit, provider, failureCause, runId, runVersion } =
        row.payload as unknown as AgentRunFailedPayload;
      if (
        context.childRunId === undefined &&
        (failureCause?.cause === "retriesExhausted" ||
          failureCause?.cause === "planAllowanceExhausted" ||
          failureCause?.cause === "workspaceCreditsDepleted" ||
          failureCause?.cause === "flexCapacityUnavailable")
      ) {
        const label =
          failureCause.cause === "retriesExhausted"
            ? `${historicalProviderName(context.providers, failureCause.provider)} did not answer`
            : runFailureWords(failureCause, context.locale);
        if (label !== undefined)
          return {
            label,
            retry: { turn: { runId, expectedRunVersion: runVersion }, cause: failureCause },
          };
      }
      if (processExit === undefined || provider === undefined) {
        if (
          failureCause?.cause === "setupFailed" &&
          (failureCause.code === "provider.unavailable" ||
            failureCause.code === "git.action.unavailable")
        ) {
          return { label: failureCause.message };
        }
        return undefined;
      }
      return {
        label: TURN_ENDED_LABEL,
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
    read: () => ({ label: WSL_NOT_ANSWERING_LABEL }),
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
      return { label: PROVIDER_RESTARTED_LABEL, detail: `${name} is back` };
    },
  },
  "provider-crash-loop": {
    noticeKind: "providerCrashLoop",
    tone: "caution",
    read: (row, context) => {
      const notice = row.payload as unknown as Notice<"providerCrashLoop">;
      const name = providerNameOf(context.providers, notice.provider);
      return { label: PROVIDER_CRASH_LOOP_LABEL, detail: endDetail(name, notice) };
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
  converted: {
    wireType: "session.converted",
    tone: "quiet",
    read: (row) => {
      const conversion = row.payload as unknown as SessionConvertedPayload;
      const { copiedCount, skippedCount } = conversion;
      const copied = `${quantity(copiedCount, "file")} copied`;
      const skipped = skippedCount === 0 ? "" : ` · ${formatCount(skippedCount)} not copied`;
      return { label: `${CONVERTED_TO_PROJECT_LABEL} · ${copied}${skipped}`, conversion };
    },
  },
  "worktree-created": {
    // The earlier creation event reserves a name before Git tries it.
    wireType: "worktree.bound",
    tone: "quiet",
    read: (row) => {
      const { name, baseRef } = row.payload as unknown as WorktreeBoundPayload;
      return { label: `${WORKTREE_LABEL} ${name} ${CREATED_OFF_LABEL} ${baseRef}` };
    },
  },
  "working-folder-moved": {
    wireType: "workspace.prepared",
    tone: "quiet",
    read: (row) => {
      const { movedTo } = row.payload as unknown as WorkspaceLifecyclePayload;
      if (!movedTo) return undefined;
      return {
        label:
          movedTo.kind === "repoRoot"
            ? MOVED_TO_REPO_ROOT_LABEL
            : `${MOVED_TO_WORKTREE_LABEL} ${movedTo.name}`,
      };
    },
  },
  "worktree-removed": {
    wireType: "worktree.retired",
    tone: "quiet",
    read: (row) => {
      const { name } = row.payload as unknown as WorktreeRetiredPayload;
      return name === undefined
        ? undefined
        : { label: `${WORKTREE_LABEL} ${name} ${REMOVED_LABEL}` };
    },
  },
  "swept-to-checkout": {
    wireType: "session.sweptToCheckout",
    tone: "quiet",
    read: (row) => {
      const { worktreeId } = row.payload as unknown as SessionSweptToCheckoutPayload;
      return { label: SWEPT_TO_CHECKOUT_LABEL, sweptFrom: worktreeId };
    },
  },
  "main-checkout-operation": {
    noticeKind: "mainCheckoutOperationAppeared",
    tone: "quiet",
    read: (row) => {
      const { operation } = row.payload as unknown as Notice<"mainCheckoutOperationAppeared">;
      const name = {
        merge: "Merge",
        rebase: "Rebase",
        bisect: "Bisect",
        cherryPick: "Cherry-pick",
        revert: "Revert",
      }[operation];
      return { label: `${name} ${MAIN_CHECKOUT_OPERATION_LABEL}` };
    },
  },
  "worktree-rebuilt": {
    noticeKind: "worktreeRebuilt",
    tone: "quiet",
    read: (row) => {
      const notice = row.payload as unknown as Notice<"worktreeRebuilt">;
      return { label: `${WORKTREE_REBUILT_LABEL} ${notice.branch}` };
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
      return { label: `${CAPTURES_LEFT_BEHIND_LABEL} ${folder}` };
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
