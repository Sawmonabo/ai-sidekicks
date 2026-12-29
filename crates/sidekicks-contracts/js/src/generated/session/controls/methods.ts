// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// A session's own controls and the reads behind its composer chips, the compaction of its conversation among them. Every method names the session it acts on, and every setting it changes belongs to that session alone.

import type { SubscribeAcknowledgmentResponse } from "../../jsonrpc/streaming.js";
import type { McpServerStatus } from "../../mcp/server.js";
import type { EmptyPayload } from "../../method-descriptor.js";
import type { ProviderUsageAccount } from "../../provider/account/methods.js";
import type {
  McpConnectionOrigin,
  ProviderCommandEntry,
  ProviderPromptArgument,
  ProviderPromptInvocation,
} from "../../provider/driver/commands.js";
import type { SessionContextCompactResponse } from "../../provider/driver/compaction.js";
import type { ProviderId } from "../../provider/id.js";
import type { Sha256Hex } from "../../release-manifest.js";
import type { AgentQueueItemCreateResponse, FirstSendDestination } from "../../run/queue.js";
import type { SessionBudgetState, TokensPerRun, UsdMicros } from "../cost.js";
import type { SessionId } from "../id.js";
import type { SessionWebhookId } from "../messaging.js";
import type { LowerCreditChoice } from "./events.js";

/** Maximum number of event names one session webhook accepts. */
export const SESSION_WEBHOOK_EVENT_LIMIT = 16 as const;

/**
 * The selected action. A client cannot pick a different destination.
 */
export type SessionUsageAnswer =
  | {
      action: "lowerCredit";
      /**
       * The original lead revision and login, as recorded in the offer.
       */
      sourceDigest: Sha256Hex;
      /**
       * Which action the person pressed.
       */
      choice: LowerCreditChoice;
    }
  | {
      action: "continue";
      /**
       * The login on which the notice appeared.
       */
      account: ProviderUsageAccount;
      /**
       * The exact notice the person saw.
       */
      occurrence: Sha256Hex;
    };
/**
 * The five permission levels, most careful first, the same five words on every provider. Only
 * the first three ever ask the person; at `sandboxed` and `yolo` the daemon answers every ask
 * itself. Plan is not a level: it is the session's mode.
 */
export type PermissionLevel = "readonly" | "ask" | "reviewed" | "sandboxed" | "yolo";
/**
 * Whether the session's next turns plan or build: the composer's mode control.
 */
export type SessionMode = "build" | "plan";
/**
 * Whom a session's switch of a tool server reaches: the session alone, or its whole project,
 * every later session of it starting with the switch, as the session's provider keeps it.
 */
export type McpServerSwitchScope = "session" | "project";
/**
 * Whether the provider handled this line without starting a conversation turn.
 */
export type SessionCommandAnswer =
  | {
      status: "notAnswered";
    }
  | {
      status: "choose";
      /**
       * The choices to show.
       */
      choices: SessionCommandChoice[];
    }
  | {
      status: "applyControl";
      /**
       * The control’s primary slash word.
       */
      word: string;
      /**
       * The exact argument supplied by the person.
       */
      value: string;
    }
  | {
      status: "answered";
      /**
       * The driver's answer for display beside the draft, absent if there is nothing to show.
       */
      line?: string;
    };
/**
 * The daemon-minted id of one side question, echoed on its answer.
 */
export type SideQuestionId = string & { readonly __brand: "SideQuestionId" };
/**
 * A side question's text: a message sent into a provider turn, uncapped like any other
 * message; not blank and free of NUL.
 */
export type SideQuestionText = string;
/**
 * What a review covers: the working tree, the staged set, or the branch against its base.
 */
export type SessionReviewTarget = "workingTree" | "staged" | "branch";
/**
 * Where a provider session typed in a terminal stands.
 */
export type TerminalProviderSessionState = "working" | "idle" | "unreachable";

/**
 * One active subscription, without the token or its digest.
 */
export interface SessionWebhook {
  /**
   * The non-secret route component.
   */
  subscriptionId: SessionWebhookId;
  /**
   * The source the person authorized.
   */
  source: string;
  /**
   * The events allowed through this route.
   *
   * @minItems 1
   * @maxItems 16
   */
  events:
    | [string]
    | [string, string]
    | [string, string, string]
    | [string, string, string, string]
    | [string, string, string, string, string]
    | [string, string, string, string, string, string]
    | [string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ];
  /**
   * False after a change of conversation or payer. A new opt-in is required.
   */
  available: boolean;
}
/**
 * The source label and event names the person chooses for one session.
 */
export interface SessionWebhookCreateRequest {
  /**
   * The receiving session.
   */
  sessionId: SessionId;
  /**
   * The verified source label kept with every event.
   */
  source: string;
  /**
   * Exact, case-sensitive event names.
   *
   * @minItems 1
   * @maxItems 16
   */
  events:
    | [string]
    | [string, string]
    | [string, string, string]
    | [string, string, string, string]
    | [string, string, string, string, string]
    | [string, string, string, string, string, string]
    | [string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string]
    | [string, string, string, string, string, string, string, string, string, string, string]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ]
    | [
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
        string,
      ];
}
/**
 * The only reply that includes the original bearer token.
 */
export interface SessionWebhookCreateResponse {
  /**
   * The receiving session.
   */
  sessionId: SessionId;
  /**
   * The new grant.
   */
  subscription: SessionWebhook;
  /**
   * The listener's redacted credential type, shown once.
   */
  token: string;
}
/**
 * The subscriptions in this session, in creation order.
 */
export interface SessionWebhookListResponse {
  /**
   * The receiving session.
   */
  sessionId: SessionId;
  /**
   * Each independently revocable grant.
   */
  subscriptions: SessionWebhook[];
}
/**
 * Stop one grant without changing any other source or session.
 */
export interface SessionWebhookRevokeRequest {
  /**
   * The session the person is viewing.
   */
  sessionId: SessionId;
  /**
   * The exact grant to remove.
   */
  subscriptionId: SessionWebhookId;
}
/**
 * The one input every session read takes: the session.
 */
export interface SessionAddressedRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
}
/**
 * The acknowledgment an operation with nothing more to say answers with.
 */
export interface SessionAcknowledgment {
  /**
   * The session.
   */
  sessionId: SessionId;
}
/**
 * A response to the specific provider occurrence shown in the session.
 */
export interface SessionUsageAnswerRequest {
  /**
   * The lead's session.
   */
  sessionId: SessionId;
  /**
   * The offered action and its original identity.
   */
  answer: SessionUsageAnswer;
}
/**
 * Chooses a level from the next ask. Choosing Ask while it temporarily replaces Reviewed
 * keeps Ask. Open cards stay open.
 */
export interface SessionPermissionLevelUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * For an edited retry, require the draft's previous destination before applying the change.
   */
  firstSend?: FirstSendDestination;
  /**
   * The level to move to.
   */
  level: PermissionLevel;
}
/**
 * The level the session now stands at.
 */
export interface SessionPermissionLevelUpdateResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The level it stands at.
   */
  level: PermissionLevel;
}
/**
 * Sets the session's mode.
 */
export interface SessionModeUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * For an edited retry, require the draft's previous destination before applying the change.
   */
  firstSend?: FirstSendDestination;
  /**
   * The mode to run in.
   */
  mode: SessionMode;
}
/**
 * The mode the session now runs in.
 */
export interface SessionModeUpdateResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The mode it runs in.
   */
  mode: SessionMode;
}
/**
 * Sets this session's own auto-compact bound from its next turn, as a percent of the window;
 * `null` returns the session to the Settings default. The accepted range comes from the provider's
 * live figures, so the daemon refuses a percent outside it; the type bounds only a percent.
 */
export interface SessionAutoCompactUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The provider whose range the user saw.
   */
  provider: ProviderId;
  /**
   * The full model window the slider or command used to select the bound.
   */
  modelWindowTokens: number;
  /**
   * The bound, or `null` for the Settings default.
   */
  percent: number | null;
}
/**
 * The bound the session compacts at from its next turn, and whether it is its own.
 */
export interface SessionAutoCompactUpdateResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The bound.
   */
  percent: number;
  /**
   * Whether the bound is the session's own rather than the Settings default.
   */
  sessionOverride: boolean;
}
/**
 * One tool server of this session. `enabled` is whether it is on: for a session whose switch is
 * its own, its own switch, off too where every live leg reporting the server had its provider
 * switch it off; for one whose switch is the project's, the provider's own report.
 * `pendingUntilNextTurn` says a switch flipped mid-turn waits for the next turn. `reason` is the
 * failure or sign-in reason, carried for a server that is not working.
 */
export interface SessionMcpServer {
  /**
   * The server's name.
   */
  serverName: string;
  /**
   * The server's connection state.
   */
  status: McpServerStatus;
  /**
   * Why the server is not working, where it is not.
   */
  reason?: string;
  /**
   * Whether the server is on: the session's own switch, unless every live leg reporting it
   * had its provider switch it off, or the provider's own report where the switch is the
   * project's.
   */
  enabled: boolean;
  /**
   * Whether a switch flipped mid-turn waits for the next turn.
   */
  pendingUntilNextTurn: boolean;
}
/**
 * The session's whole server list, sent again on every change.
 */
export interface SessionMcpServerList {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * Its servers.
   */
  servers: SessionMcpServer[];
  /**
   * Whom a switch of one of them reaches.
   */
  switchScope: McpServerSwitchScope;
  /**
   * Whether the provider has reported the session's servers yet: `false` while a session whose
   * list is the provider's own report has neither a live report nor a kept one, so an empty
   * list means not yet read rather than none.
   */
  hasProviderReported: boolean;
}
/**
 * Turns one server on or off: for the session alone, or for its project where the list's
 * `switchScope` says the switch is the project's.
 */
export interface SessionMcpServerEnabledUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The server.
   */
  serverName: string;
  /**
   * Whether it is on.
   */
  enabled: boolean;
}
/**
 * The switch as the session now holds it.
 */
export interface SessionMcpServerEnabledUpdateResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The server.
   */
  serverName: string;
  /**
   * Whether it is on.
   */
  enabled: boolean;
}
/**
 * Lists what one working server offers, for `Attach a resource…`.
 */
export interface McpResourceListRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The server.
   */
  serverName: string;
}
/**
 * One resource as the server describes it.
 */
export interface SessionMcpResource {
  /**
   * The listed connection and registration. Absent when the provider reads the URI itself.
   */
  origin?: McpConnectionOrigin;
  /**
   * The resource's address on its server.
   */
  uri: string;
  /**
   * The resource's name.
   */
  name: string;
  /**
   * Its title, where the server gives one.
   */
  title?: string;
  /**
   * Its description, where the server gives one.
   */
  description?: string;
  /**
   * Its media type, where the server gives one.
   */
  mimeType?: string;
  /**
   * Its size in bytes, where the server gives one.
   */
  size?: number;
}
/**
 * The server's resources.
 */
export interface McpResourceListResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The server.
   */
  serverName: string;
  /**
   * Its resources.
   */
  resources: SessionMcpResource[];
  /**
   * Whether every page was read; `false` where a page cap stopped the read.
   */
  complete: boolean;
}
/**
 * Reads a published prompt on the session's existing server connection.
 */
export interface SessionMcpPromptReadRequest {
  /**
   * The session the composer is in.
   */
  sessionId: SessionId;
  /**
   * The connection and registration the person selected.
   */
  origin: McpConnectionOrigin;
  /**
   * The server that published the prompt.
   */
  serverName: string;
  /**
   * Its prompt's name.
   */
  name: string;
  /**
   * Named arguments as declared by the server.
   */
  arguments: {
    [k: string]: string | undefined;
  };
}
/**
 * The returned text for the person to edit before sending.
 */
export interface SessionMcpPromptReadResponse {
  /**
   * The prompt's text blocks, in order.
   */
  text: string;
}
/**
 * One prompt a working tool server publishes, listed under the server's name.
 */
export interface SessionServerPrompt {
  /**
   * How the composer invokes this prompt.
   */
  invocation: ProviderPromptInvocation;
  /**
   * The named inputs to a prompt read.
   */
  arguments: ProviderPromptArgument[];
  /**
   * The server.
   */
  serverName: string;
  /**
   * The prompt's name.
   */
  name: string;
  /**
   * Its title, where the server gives one.
   */
  title?: string;
  /**
   * Its description, where the server gives one.
   */
  description?: string;
}
/**
 * The `/` list's provider half: the live process's slash commands, or while none runs the list
 * read at rest, as its provider publishes them, and each working server's prompts. It is sent
 * whole on every change: a new process, the provider's own list-changed push, a server coming up
 * or going down.
 */
export interface SessionProviderCommandList {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * Whether a skill's exact name occupies the same slash namespace as a command.
   */
  skillsUseSlash: boolean;
  /**
   * The provider's commands.
   */
  commands: ProviderCommandEntry[];
  /**
   * The working servers' prompts.
   */
  serverPrompts: SessionServerPrompt[];
}
/**
 * A typed command the session's provider can apply without a turn.
 */
export interface SessionProviderCommandRequest {
  /**
   * The session to change.
   */
  sessionId: SessionId;
  /**
   * The whole command, including the slash.
   */
  text: string;
}
/**
 * A value offered for a provider command, in the order supplied by the provider.
 */
export interface SessionCommandChoice {
  /**
   * What to display.
   */
  label: string;
  /**
   * The complete command to submit on selection.
   */
  command: string;
  /**
   * Whether this is the session’s current choice.
   */
  selected: boolean;
}
/**
 * Asks a side question in a throwaway copy of the conversation.
 */
export interface SessionSideQuestionAskRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The question.
   */
  question: SideQuestionText;
}
/**
 * The id the answer will carry; the answer arrives later as an event.
 */
export interface SessionSideQuestionAskResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The side question's id.
   */
  sideQuestionId: SideQuestionId;
}
/**
 * Asks the provider to compact the session's conversation. At rest it compacts at once; behind a
 * running turn, or behind items already waiting on the lead's queue, it waits there as the
 * session's next item and compacts when the turn before it ends, answered `held`. The answer's
 * `refused` and `failed` arms are data a caller branches on, never a refusal.
 */
export interface SessionContextCompactRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * A call again under the same key answers the item the first held, or, while the first
   * still compacts at rest, what it answers.
   */
  clientIdempotencyKey: string;
}
/**
 * Starts the provider's own review as the session's next queued item: admitted at once on an
 * idle session, behind a running turn otherwise, and waking a session with no process as a
 * message does. Answers the queued item as a send answers it; its report lands as the agent's
 * reply.
 */
export interface SessionCodeReviewStartRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * A start again under the same key answers the review the first queued.
   */
  clientIdempotencyKey: string;
  /**
   * What the review covers.
   */
  target: SessionReviewTarget;
}
/**
 * Sets or clears this session's own bound on how many steps one turn may take, from its next
 * turn. `null` returns the session to the machine's own value; a bound below one is refused.
 */
export interface SessionMaxStepsUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The bound, or `null` for the machine's own value.
   */
  maxStepsPerTurn: number | null;
}
/**
 * The stored override; absent after a clear.
 */
export interface SessionMaxStepsUpdateResponse {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The stored bound, absent after a clear.
   */
  maxStepsPerTurn?: number;
}
/**
 * Sets or clears this session's own `Spend limit`, in micro-dollars; `null` is `Unlimited`.
 * Saving a higher limit carries on the turns the limit stopped.
 */
export interface SessionSpendLimitUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The limit, or `null` for `Unlimited`.
   */
  spendLimitUsdMicros: UsdMicros | null;
}
/**
 * Sets or clears this session's own `Tokens per run`; `null` is `Unlimited`. Saving a higher limit
 * carries on the run the limit stopped.
 */
export interface SessionTokensPerRunUpdateRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The limit, or `null` for `Unlimited`.
   */
  tokensPerRun: TokensPerRun | null;
}
/**
 * One provider session a person typed in a terminal, inside that provider's shared service.
 */
export interface TerminalProviderSession {
  /**
   * The provider.
   */
  provider: ProviderId;
  /**
   * The session's name, else the start of its first message, else its thread id.
   */
  name: string;
  /**
   * Whether `name` is the session's own name, which a model may name it by, rather than the
   * start of its first message or its thread id.
   */
  isNamed: boolean;
  /**
   * The provider's thread id.
   */
  threadId: string;
  /**
   * Where it stands.
   */
  state: TerminalProviderSessionState;
  /**
   * The folder it runs in; absent where the provider names none, as for a session whose read
   * failed.
   */
  folder?: string;
  /**
   * The model it runs on; absent where the provider names none.
   */
  model?: string;
}
/**
 * The words a person reads for one provider that has sessions typed in a terminal.
 */
export interface TerminalSessionProvider {
  /**
   * The provider.
   */
  provider: ProviderId;
  /**
   * The provider's name as a person reads it.
   */
  name: string;
  /**
   * The command a person types in a terminal to pick up one of the provider's sessions typed
   * there again.
   */
  resumeCommand: string;
}
/**
 * The provider sessions typed in a terminal, read off the same directory entries the agents'
 * `session_list` names. Empty while the provider's switch that reaches sessions started in a
 * terminal is off.
 */
export interface ProviderTerminalSessionListResponse {
  /**
   * The sessions.
   */
  sessions: TerminalProviderSession[];
  /**
   * Each provider with at least one session in `sessions`, in the provider table's order.
   */
  providers: TerminalSessionProvider[];
}

export {
  validatePermissionLevel,
  validateSessionMode,
  validateSessionReviewTarget,
  validateSideQuestionId,
  validateSideQuestionText,
} from "../../checks/session/controls/methods.js";

/** The methods of {@link SESSION_CONTROL_METHOD_DESCRIPTORS}, each with its kind. */
export interface SessionControlMethodDescriptors {
  readonly "session.webhooks.list": {
    readonly method: "session.webhooks.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.webhooks.create": {
    readonly method: "session.webhooks.create";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.webhooks.revoke": {
    readonly method: "session.webhooks.revoke";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.permissionLevel.update": {
    readonly method: "session.permissionLevel.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.usage.respond": {
    readonly method: "session.usage.respond";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.mode.update": {
    readonly method: "session.mode.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.autoCompact.update": {
    readonly method: "session.autoCompact.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.mcpServer.subscribe": {
    readonly method: "session.mcpServer.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.mcpServer.enabled.update": {
    readonly method: "session.mcpServer.enabled.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.mcpPrompt.read": {
    readonly method: "session.mcpPrompt.read";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "mcp.resource.list": {
    readonly method: "mcp.resource.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.providerCommand.answer": {
    readonly method: "session.providerCommand.answer";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.providerCommand.subscribe": {
    readonly method: "session.providerCommand.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.sideQuestion.ask": {
    readonly method: "session.sideQuestion.ask";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.context.compact": {
    readonly method: "session.context.compact";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "session.codeReview.start": {
    readonly method: "session.codeReview.start";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: true;
    readonly takesCallSlot: true;
  };
  readonly "session.definition.reload": {
    readonly method: "session.definition.reload";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.maxSteps.update": {
    readonly method: "session.maxSteps.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.spendLimit.update": {
    readonly method: "session.spendLimit.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.tokensPerRun.update": {
    readonly method: "session.tokensPerRun.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.terminalSession.list": {
    readonly method: "provider.terminalSession.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link SESSION_CONTROL_METHOD_DESCRIPTORS}. */
export interface SessionControlMethodTypes {
  readonly "session.webhooks.list": {
    readonly params: SessionAddressedRequest;
    readonly result: SessionWebhookListResponse;
  };
  readonly "session.webhooks.create": {
    readonly params: SessionWebhookCreateRequest;
    readonly result: SessionWebhookCreateResponse;
  };
  readonly "session.webhooks.revoke": {
    readonly params: SessionWebhookRevokeRequest;
    readonly result: SessionAcknowledgment;
  };
  readonly "session.permissionLevel.update": {
    readonly params: SessionPermissionLevelUpdateRequest;
    readonly result: SessionPermissionLevelUpdateResponse;
  };
  readonly "session.usage.respond": {
    readonly params: SessionUsageAnswerRequest;
    readonly result: SessionAcknowledgment;
  };
  readonly "session.mode.update": {
    readonly params: SessionModeUpdateRequest;
    readonly result: SessionModeUpdateResponse;
  };
  readonly "session.autoCompact.update": {
    readonly params: SessionAutoCompactUpdateRequest;
    readonly result: SessionAutoCompactUpdateResponse;
  };
  readonly "session.mcpServer.subscribe": {
    readonly params: SessionAddressedRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: SessionMcpServerList;
  };
  readonly "session.mcpServer.enabled.update": {
    readonly params: SessionMcpServerEnabledUpdateRequest;
    readonly result: SessionMcpServerEnabledUpdateResponse;
  };
  readonly "session.mcpPrompt.read": {
    readonly params: SessionMcpPromptReadRequest;
    readonly result: SessionMcpPromptReadResponse;
  };
  readonly "mcp.resource.list": {
    readonly params: McpResourceListRequest;
    readonly result: McpResourceListResponse;
  };
  readonly "session.providerCommand.answer": {
    readonly params: SessionProviderCommandRequest;
    readonly result: SessionCommandAnswer;
  };
  readonly "session.providerCommand.subscribe": {
    readonly params: SessionAddressedRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: SessionProviderCommandList;
  };
  readonly "session.sideQuestion.ask": {
    readonly params: SessionSideQuestionAskRequest;
    readonly result: SessionSideQuestionAskResponse;
  };
  readonly "session.context.compact": {
    readonly params: SessionContextCompactRequest;
    readonly result: SessionContextCompactResponse;
  };
  readonly "session.codeReview.start": {
    readonly params: SessionCodeReviewStartRequest;
    readonly result: AgentQueueItemCreateResponse;
  };
  readonly "session.definition.reload": {
    readonly params: SessionAddressedRequest;
    readonly result: SessionAcknowledgment;
  };
  readonly "session.maxSteps.update": {
    readonly params: SessionMaxStepsUpdateRequest;
    readonly result: SessionMaxStepsUpdateResponse;
  };
  readonly "session.spendLimit.update": {
    readonly params: SessionSpendLimitUpdateRequest;
    readonly result: SessionBudgetState;
  };
  readonly "session.tokensPerRun.update": {
    readonly params: SessionTokensPerRunUpdateRequest;
    readonly result: SessionBudgetState;
  };
  readonly "provider.terminalSession.list": {
    readonly params: EmptyPayload;
    readonly result: ProviderTerminalSessionListResponse;
  };
}
/** The session-control methods' wire contract: name, procedure type and types. */
export const SESSION_CONTROL_METHOD_DESCRIPTORS: SessionControlMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.webhooks.list": /* @__PURE__ */ Object.freeze({
      method: "session.webhooks.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.webhooks.create": /* @__PURE__ */ Object.freeze({
      method: "session.webhooks.create",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.webhooks.revoke": /* @__PURE__ */ Object.freeze({
      method: "session.webhooks.revoke",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.permissionLevel.update": /* @__PURE__ */ Object.freeze({
      method: "session.permissionLevel.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.usage.respond": /* @__PURE__ */ Object.freeze({
      method: "session.usage.respond",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.mode.update": /* @__PURE__ */ Object.freeze({
      method: "session.mode.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.autoCompact.update": /* @__PURE__ */ Object.freeze({
      method: "session.autoCompact.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.mcpServer.subscribe": /* @__PURE__ */ Object.freeze({
      method: "session.mcpServer.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.mcpServer.enabled.update": /* @__PURE__ */ Object.freeze({
      method: "session.mcpServer.enabled.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.mcpPrompt.read": /* @__PURE__ */ Object.freeze({
      method: "session.mcpPrompt.read",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "mcp.resource.list": /* @__PURE__ */ Object.freeze({
      method: "mcp.resource.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.providerCommand.answer": /* @__PURE__ */ Object.freeze({
      method: "session.providerCommand.answer",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.providerCommand.subscribe": /* @__PURE__ */ Object.freeze({
      method: "session.providerCommand.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.sideQuestion.ask": /* @__PURE__ */ Object.freeze({
      method: "session.sideQuestion.ask",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.context.compact": /* @__PURE__ */ Object.freeze({
      method: "session.context.compact",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "session.codeReview.start": /* @__PURE__ */ Object.freeze({
      method: "session.codeReview.start",
      procedureType: "mutation",
      mutating: true,
      keyed: true,
      takesCallSlot: true,
    }),
    "session.definition.reload": /* @__PURE__ */ Object.freeze({
      method: "session.definition.reload",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.maxSteps.update": /* @__PURE__ */ Object.freeze({
      method: "session.maxSteps.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.spendLimit.update": /* @__PURE__ */ Object.freeze({
      method: "session.spendLimit.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.tokensPerRun.update": /* @__PURE__ */ Object.freeze({
      method: "session.tokensPerRun.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.terminalSession.list": /* @__PURE__ */ Object.freeze({
      method: "provider.terminalSession.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
