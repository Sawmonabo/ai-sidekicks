// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// A session's notices and flow rows: the rows its controls write, the notices about its provider and about the WSL 2 distribution it runs in, the rebuild of its worktree folder, the flag from a provider's own reviewer, the live frame of a provider's safety hold on a turn, the changes to its level and rules its process has yet to take, and the folders the person's own provider settings add to it.

import type { AgentId } from "../../agent/definition.js";
import type { ApprovalCategory, RememberedScope } from "../../approval.js";
import type { ChangeRequestIdentity } from "../../git/hosting.js";
import type { WireInstant } from "../../internal/wire-scalars.js";
import type { LastLeadModel, VoiceMode } from "../../machine/settings.js";
import type { DistroName, Place } from "../../place.js";
import type {
  ProviderUsageAccount,
  ProviderWorkspaceEmailKind,
} from "../../provider/account/methods.js";
import type { ProviderOutputSpeedLevel } from "../../provider/driver/output-speed.js";
import type { ProviderId } from "../../provider/id.js";
import type { Sha256Hex } from "../../release-manifest.js";
import type { RunId } from "../../run/id.js";
import type { ProviderTurnId } from "../../turn.js";
import type { VoiceKind } from "../../voice.js";
import type { TokensPerRun, UsdMicros } from "../cost.js";
import type { SessionId } from "../id.js";
import type {
  PermissionLevel,
  SessionMode,
  SessionReviewTarget,
  SideQuestionId,
  SideQuestionText,
} from "./methods.js";

/**
 * Which kind of notice a provider warning came from: a warning, a deprecation notice, or the
 * provider's refusal to continue the session's conversation.
 */
export type ProviderWarningSource = "warning" | "deprecation" | "refusal";
/**
 * The operation Git would report in the repository's main checkout.
 */
export type MainCheckoutOperation = "merge" | "rebase" | "bisect" | "cherryPick" | "revert";
/**
 * The answer to the specific lower-credit suggestion shown after a lead turn.
 */
export type LowerCreditChoice = "switch" | "keep" | "never";
/**
 * A press opens a browser destination or uses the same account actions as the usage controls.
 */
export type UsageLimitTarget =
  | {
      action: "open";
      /**
       * A checked browser destination.
       */
      address: string;
    }
  | {
      action: "notify";
      /**
       * Which provider email the person selected.
       */
      kind: ProviderWorkspaceEmailKind;
    }
  | {
      action: "reset";
    };
/**
 * A pending move never proves that the provider accepted the destination.
 */
export type UsagePhase = "accepting" | "leaving" | "temporary" | "returning";
/**
 * The `session.notice.posted` payload. A `settingsIgnored` report names a file and either a line
 * or a key, each where known.
 */
export type SessionNoticePostedPayload =
  | {
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * Always `settingsIgnored`.
       */
      kind: "settingsIgnored";
      /**
       * The provider whose settings were ignored.
       */
      provider: ProviderId;
      /**
       * The agent whose provider process reported it, in whose transcript it is drawn.
       */
      agentId: AgentId;
      /**
       * The settings file.
       */
      file: string;
      /**
       * The line in it.
       */
      line: number;
      /**
       * Never present: a report naming a line names no key.
       */
      key?: never;
      /**
       * The provider's own words for what it ignored, quoted from its report, where it gave any.
       */
      text?: string;
    }
  | {
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * Always `settingsIgnored`.
       */
      kind: "settingsIgnored";
      /**
       * The provider whose settings were ignored.
       */
      provider: ProviderId;
      /**
       * The agent whose provider process reported it, in whose transcript it is drawn.
       */
      agentId: AgentId;
      /**
       * The settings file, where one is known.
       */
      file?: string;
      /**
       * The key with the bad value, where one is known.
       */
      key?: string;
      /**
       * Never present: a report naming a key names no line.
       */
      line?: never;
      /**
       * The provider's own words for what it ignored, quoted from its report, where it gave any.
       */
      text?: string;
    }
  | (
      | {
          kind: "requestUpdated";
          /**
           * The session watching the request.
           */
          sessionId: SessionId;
          /**
           * Opens this exact request even after a branch change.
           */
          request: ChangeRequestIdentity;
          /**
           * The host-specific label and change counts, with no external discussion text.
           */
          summary: string;
        }
      | {
          kind: "unpricedPermissionChecks";
          /**
           * The session in which the checks ran.
           */
          sessionId: SessionId;
        }
      | {
          kind: "toolMemoryCapReached";
          /**
           * The session running the tool.
           */
          sessionId: SessionId;
          /**
           * The command as launched.
           */
          command: string;
          /**
           * The limit in effect when this command started.
           */
          capBytes: number;
        }
      | {
          kind: "toolMemoryCapUnavailable";
          /**
           * The session running the tool.
           */
          sessionId: SessionId;
          /**
           * The command as launched.
           */
          command: string;
          /**
           * The requested limit.
           */
          capBytes: number;
        }
      | {
          kind: "workflowCommand";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The confirmation of the change.
           */
          message: string;
        }
      | {
          kind: "conversationReloaded";
          /**
           * The session.
           */
          sessionId: SessionId;
        }
      | {
          kind: "reviewStarted";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * What the review covers.
           */
          target: SessionReviewTarget;
        }
      | {
          kind: "reviewFinished";
          /**
           * The session.
           */
          sessionId: SessionId;
        }
      | {
          kind: "voiceStarted";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The operation this session is ready for.
           */
          voiceKind: VoiceKind;
          /**
           * How the person speaks: held while talking, or tapped to start and stop.
           */
          mode: VoiceMode;
        }
      | {
          kind: "voiceEnded";
          /**
           * The session.
           */
          sessionId: SessionId;
        }
      | {
          kind: "goalRead";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The agent whose conversation answered.
           */
          agentId: AgentId;
          /**
           * The provider's current status and objective, or its report of no goal.
           */
          output: string;
        }
      | {
          kind: "goalNotMet";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The agent whose goal it is.
           */
          agentId: AgentId;
        }
      | {
          kind: "goalCheckUnfinished";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The agent whose goal it is.
           */
          agentId: AgentId;
        }
      | {
          kind: "providerWarning";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * Which kind of notice it came from.
           */
          source: ProviderWarningSource;
          /**
           * The warning or the driver's explanation, absent on a refusal without words.
           */
          text?: string;
          /**
           * The provider's details, where it sent any.
           */
          details?: string;
        }
      | {
          kind: "levelUnavailable";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The provider that reported the level unavailable.
           */
          provider: ProviderId;
          /**
           * The level that cannot run.
           */
          level: PermissionLevel;
        }
      | {
          kind: "levelMoved";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The level it runs at.
           */
          level: PermissionLevel;
          /**
           * Whether its next turns plan or build.
           */
          sessionMode: SessionMode;
        }
      | {
          kind: "providerUpdated";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The provider.
           */
          provider: ProviderId;
          /**
           * The version it left.
           */
          fromVersion: string;
          /**
           * The version it runs.
           */
          toVersion: string;
        }
      | {
          kind: "providerRestarted";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The provider.
           */
          provider: ProviderId;
        }
      | ((
          | {
              exitCode: unknown;
            }
          | {
              signal: unknown;
            }
          | {
              silentSeconds: unknown;
            }
          | {
              startFailure: unknown;
            }
          | {
              isEndUnread: true;
            }
        ) & {
          kind: "providerCrashLoop";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The provider.
           */
          provider: ProviderId;
          /**
           * The exit code it ended with, where it ended with one.
           */
          exitCode?: number;
          /**
           * The signal it ended on, where it ended on one.
           */
          signal?: string;
          /**
           * How long it answered nothing before the daemon ended it, in seconds, where that ended
           * it.
           */
          silentSeconds?: number;
          /**
           * The failure its last restart gave, word for word, where no ending was read.
           */
          startFailure?: string;
          /**
           * `true` where no wait could read how its last process ended and no restart failed, so
           * no other cause is known; absent otherwise.
           */
          isEndUnread?: boolean;
        })
      | {
          kind: "usageModelSwitched";
          /**
           * The session that changed.
           */
          sessionId: SessionId;
          /**
           * The visible receipt. It has no actions of its own.
           */
          switched: UsageModelSwitch;
        }
      | {
          kind: "usageNoticeChanged";
          /**
           * The session that owns both the card and its retained model.
           */
          sessionId: SessionId;
          /**
           * The latest notice state, including an unfinished settings update.
           */
          notice: UsageNotice;
          /**
           * A fork preserves prior receipts but takes no action on a copied notice.
           */
          inheritedFromParent?: true;
        }
      | {
          kind: "lowerCreditModelAnswered";
          /**
           * The session in which the person answered.
           */
          sessionId: SessionId;
          /**
           * The offer this answer belongs to.
           */
          sourceDigest: Sha256Hex;
          /**
           * The accepted choice. A switch requires a provider confirmation.
           */
          choice: LowerCreditChoice;
        }
      | {
          kind: "lowerCreditModelOffered";
          /**
           * The session receiving the suggestion.
           */
          sessionId: SessionId;
          /**
           * The lead run whose turn ended.
           */
          runId: RunId;
          /**
           * The provider's target model.
           */
          modelId: string;
          /**
           * The name in the provider's model list.
           */
          displayName: string;
          /**
           * The target model's default reasoning effort.
           */
          defaultEffort: string;
          /**
           * Identifies the original lead revision and payer without disclosing account details.
           */
          sourceDigest: Sha256Hex;
          /**
           * A fork preserves this row only as history. Its lead can receive its own offer.
           */
          inheritedFromParent?: true;
        }
      | {
          kind: "outputSpeedUnavailable";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The run whose speed changed.
           */
          runId: RunId;
          /**
           * The requested level.
           */
          requested: ProviderOutputSpeedLevel;
          /**
           * The provider's actual reading, including an unrecognized state.
           */
          declared: ProviderOutputSpeedLevel;
          /**
           * The provider's reason, where it sent one.
           */
          reason?: string;
        }
      | {
          kind: "steeredWordsBlocked";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The run whose turn took the steered words.
           */
          runId: RunId;
          /**
           * The hook's own answer, as the provider reports it, where it gave one.
           */
          words?: string;
        }
      | {
          kind: "providerMissing";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The provider.
           */
          provider: ProviderId;
          /**
           * Where the session runs.
           */
          place?: Place;
        }
      | {
          kind: "distributionRemoved";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The distribution.
           */
          distro: DistroName;
        }
      | {
          kind: "wslNotAnswering";
          /**
           * The session.
           */
          sessionId: SessionId;
        }
      | {
          kind: "distributionRestartFailed";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The distribution.
           */
          distro: DistroName;
          /**
           * The error the last start gave; absent where it printed nothing before its deadline.
           */
          error?: string;
        }
      | {
          kind: "capturesLeftBehind";
          /**
           * The affected session.
           */
          sessionId: SessionId;
          /**
           * The old project folder whose captures remain in place.
           */
          path: string;
        }
      | {
          kind: "worktreeRebuilt";
          /**
           * The session.
           */
          sessionId: SessionId;
          /**
           * The branch the tree was rebuilt from.
           */
          branch: string;
        }
      | {
          kind: "mainCheckoutOperationAppeared";
          /**
           * The session running the command.
           */
          sessionId: SessionId;
          /**
           * The run whose command was in progress.
           */
          runId: RunId;
          /**
           * What appeared, regardless of who started it.
           */
          operation: MainCheckoutOperation;
        }
      | {
          kind: "chromiumFetching";
          /**
           * The session whose call needed the browser.
           */
          sessionId: SessionId;
          /**
           * The version being fetched.
           */
          version: string;
        }
    );
/**
 * Which of a provider's reviewer signals a flag carries.
 */
export type ModerationReviewSignal = "reviewWarning" | "reviewRequired";
/**
 * A change to the session's level or rules its provider process has not taken: the process holds
 * a value from its launch that the change took away, so the change applies when the process is
 * relaunched at its next moment with no turn and no background work.
 */
export type SessionWaitingChange =
  | {
      kind: "levelMoved";
      /**
       * When the move landed.
       */
      since: WireInstant;
    }
  | {
      kind: "ruleRevoked";
      /**
       * What the rule was about, as the rule list carries it.
       */
      category: ApprovalCategory;
      /**
       * The rule's reach, words and sense, as the rule list carries them.
       */
      scope: RememberedScope;
      /**
       * When the revoke landed.
       */
      since: WireInstant;
    };
/**
 * What writes in a folder the person's own provider settings add to a session.
 */
export type SessionAddedFolderReach = "filesAndCommands" | "commandsOnly";

/**
 * The `session.sideQuestion.answered` payload: the person's question and the provider's answer,
 * each as written. The aside never enters the conversation.
 */
export interface SessionSideQuestionAnsweredPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The side question.
   */
  sideQuestionId: SideQuestionId;
  /**
   * The question, as written.
   */
  question: SideQuestionText;
  /**
   * The provider's answer, as written.
   */
  answer: string;
}
/**
 * The `agent.run.stepLimit.reached` payload: a turn reached the step bound and ended there, and
 * the run then ends as interrupted. `count` is the bound reached, drawn beside `Continue`.
 */
export interface AgentRunStepLimitReachedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  runId: RunId;
  /**
   * The version at the crossing, which guards Continue against a later interruption.
   */
  runVersion: number;
  /**
   * The bound reached.
   */
  count: number;
}
/**
 * The `session.spendLimit.reached` payload: the session's spend passed its `Spend limit`, so
 * every running turn in it stopped. `spendLimitUsdMicros` is the limit, drawn beside `Raise
 * limit`.
 */
export interface SessionSpendLimitReachedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The limit passed.
   */
  spendLimitUsdMicros: UsdMicros;
}
/**
 * The `agent.run.tokenLimit.reached` payload: the run passed its `Tokens per run` and ended, and
 * the next message starts a new run. `tokenLimit` is the limit, drawn beside `Raise limit`.
 */
export interface AgentRunTokenLimitReachedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  runId: RunId;
  /**
   * The limit passed.
   */
  tokenLimit: TokensPerRun;
}
/**
 * A provider's safety hold on a turn (`active`) or its release, with the faster model the
 * provider names, as sent. Relayed live on the run's state stream and never kept, so a re-opened
 * session does not show it again.
 */
export interface RunSafetyBufferingUpdatedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  runId: RunId;
  /**
   * The provider's turn id.
   */
  turnId: ProviderTurnId;
  /**
   * Whether the hold is on.
   */
  active: boolean;
  /**
   * The faster model the provider names, where it names one.
   */
  fasterModel?: string;
}
/**
 * A visible provider label and the action behind it.
 */
export interface UsageLimitAction {
  /**
   * Verbatim button label.
   */
  label: string;
  /**
   * What a press requests.
   */
  target: UsageLimitTarget;
}
/**
 * The latest session remedy. Dismissing the card does not release the model to restore.
 */
export interface UsageNotice {
  /**
   * The original login for workspace and reset actions.
   */
  account: ProviderUsageAccount;
  /**
   * A backend occurrence can update its words without offering the same decision twice.
   */
  occurrence: Sha256Hex;
  /**
   * Absent once the banner has settled.
   */
  card?: UsageLimitCard;
  /**
   * Kept until a confirmed return or a superseding manual selection.
   */
  route?: UsageRoute;
}
/**
 * The exact model, effort and window on both sides of an automatic switch.
 */
export interface UsageRoute {
  /**
   * The person's prior choice.
   */
  ordinary: LastLeadModel;
  /**
   * The confirmed catalog destination.
   */
  temporary: LastLeadModel;
  /**
   * The destination name for the next confirmed receipt.
   */
  displayName: string;
  /**
   * Whether an interrupted settings update needs reconciliation.
   */
  phase: UsagePhase;
}
/**
 * A single historical receipt, written with the binding it describes.
 */
export interface UsageModelSwitch {
  /**
   * The provider's name for the newly selected model.
   */
  displayName: string;
  /**
   * True when ordinary usage returned.
   */
  restored: boolean;
}
/**
 * The provider's text and offered actions, without its private response or raw action names.
 */
export interface UsageLimitCard {
  /**
   * The provider's title. A time placeholder is filled in the machine's clock.
   */
  title: string;
  /**
   * The provider can leave the explanation empty.
   */
  description: string;
  /**
   * The instant for the provider's time placeholder, when known.
   */
  resetsAt?: WireInstant;
  /**
   * Only provider-supported actions, in the order offered.
   *
   * @maxItems 8
   */
  actions:
    | []
    | [UsageLimitAction]
    | [UsageLimitAction, UsageLimitAction]
    | [UsageLimitAction, UsageLimitAction, UsageLimitAction]
    | [UsageLimitAction, UsageLimitAction, UsageLimitAction, UsageLimitAction]
    | [UsageLimitAction, UsageLimitAction, UsageLimitAction, UsageLimitAction, UsageLimitAction]
    | [
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
      ]
    | [
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
      ]
    | [
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
        UsageLimitAction,
      ];
  /**
   * A new turn retires a dismissible notice.
   */
  dismissOnTurn: boolean;
  /**
   * Whether the person can continue on the provider's automatic model.
   */
  canContinue: boolean;
}
/**
 * The `approval.reviewer.flagged` payload: a warning or a required review from the provider's own
 * reviewer, drawn as one row in the provider's words. `eventId` names the item the flag is about;
 * `text` is the words the row shows.
 */
export interface ApprovalReviewerFlaggedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  runId: RunId;
  /**
   * The agent.
   */
  agentId: AgentId;
  /**
   * The item the flag is about.
   */
  eventId: string;
  /**
   * Which signal it carries.
   */
  signal: ModerationReviewSignal;
  /**
   * The words the row shows.
   */
  text: string;
}
/**
 * The `session.waitingChanges.changed` payload: the changes the session's process has not taken,
 * as `session.read`'s `waitingChanges` reads them after the change.
 */
export interface SessionWaitingChangesChangedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The changes waiting now, empty when none does.
   */
  waitingChanges: SessionWaitingChange[];
}
/**
 * A folder outside the session's worktree that the person's own provider settings, or their
 * administrator's, let the session write, as the provider reports it.
 */
export interface SessionAddedFolder {
  /**
   * The folder, as the settings write it.
   */
  path: string;
  /**
   * What writes there.
   */
  reach: SessionAddedFolderReach;
}
/**
 * The `session.addedFolders.changed` payload: the folders the person's own provider settings add
 * to the session, as `session.read`'s `addedFolders` reads them after the change.
 */
export interface SessionAddedFoldersChangedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The folders added now, empty when none is.
   */
  addedFolders: SessionAddedFolder[];
}

export {
  validateAgentRunStepLimitReachedPayload,
  validateAgentRunTokenLimitReachedPayload,
  validateApprovalReviewerFlaggedPayload,
  validateLowerCreditChoice,
  validateMainCheckoutOperation,
  validateModerationReviewSignal,
  validateProviderWarningSource,
  validateSessionAddedFolder,
  validateSessionAddedFolderReach,
  validateSessionAddedFoldersChangedPayload,
  validateSessionNoticePostedPayload,
  validateSessionSideQuestionAnsweredPayload,
  validateSessionSpendLimitReachedPayload,
  validateSessionWaitingChange,
  validateSessionWaitingChangesChangedPayload,
  validateUsageLimitAction,
  validateUsageLimitCard,
  validateUsageLimitTarget,
  validateUsageModelSwitch,
  validateUsageNotice,
  validateUsagePhase,
  validateUsageRoute,
} from "../../checks/session/controls/events.js";
