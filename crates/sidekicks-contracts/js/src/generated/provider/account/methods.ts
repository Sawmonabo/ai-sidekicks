// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Account discovery, management, usage and the namespace's method table.

import type { WireDate, WireInstant } from "../../internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "../../jsonrpc/streaming.js";
import type { KeychainRefusalCause } from "../../keychain.js";
import type { EmptyPayload } from "../../method-descriptor.js";
import type { UsdMicros } from "../../session/cost.js";
import type { SessionId } from "../../session/id.js";
import type { WorkflowRunId } from "../../workflow/run/id.js";
import type { ProviderId } from "../id.js";
import type { ProviderRequest } from "../settings.js";
import type {
  BillingMode,
  CredentialGeneration,
  ProviderAccount,
  ProviderAccountHealthState,
  ProviderAccountId,
  ProviderAccountListRequest,
  ProviderAccountListResponse,
  ProviderAccountMemoryImportOutcome,
  ProviderAccountNotification,
  ProviderAccountUsageWindow,
  ProviderCredentialRemedy,
} from "./record.js";
import type {
  ProviderAccountCredentialHomeResetRequest,
  ProviderAccountCredentialHomeResetResponse,
  ProviderAccountRegisterRequest,
  ProviderAccountRegisterResponse,
  ProviderAccountSignInAttemptCancelRequest,
  ProviderAccountSignInAttemptCancelResponse,
  ProviderAccountSignInCodeSubmitRequest,
  ProviderAccountSignInCodeSubmitResponse,
  ProviderAccountSignInRequest,
  ProviderAccountSignInResponse,
} from "./sign-in.js";

/** The longest model id on a usage row, as the provider names it. */
export const PROVIDER_ACCOUNT_USAGE_MODEL_MAX_LEN = 256 as const;

/**
 * The update renamed an account the person did not name: only an account added from a
 * pasted token or API key carries a typed name.
 */
export const PROVIDER_ACCOUNT_RENAME_REFUSED_CODE = "provider.account.renameRefused" as const;

/** No account is registered for the provider a run needs, so the run is not admitted. */
export const PROVIDER_ACCOUNT_NOT_REGISTERED_CODE = "provider.account.notRegistered" as const;

/**
 * A run bound to the account is live, or a workflow step waits on it, so it is not removed;
 * the refusal names the sessions or the workflow runs.
 */
export const PROVIDER_ACCOUNT_IN_USE_CODE = "provider.account.inUse" as const;

/** Another operation holds the account or a sign-in may still be using its browser callback. */
export const PROVIDER_ACCOUNT_SIGN_IN_IN_FLIGHT_CODE = "provider.account.signInInFlight" as const;

/** The keychain could not confirm deletion or cleanup of a pasted credential. */
export const PROVIDER_ACCOUNT_CREDENTIAL_DESTROY_REFUSED_CODE =
  "provider.account.credentialDestroyRefused" as const;

/**
 * The named account is not signed in, so it is refused as a switch target before anything
 * moves.
 */
export const PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE = "provider.account.notAuthenticated" as const;

/** All applicable folders of this provider have already been imported. */
export const PROVIDER_ACCOUNT_MEMORY_ALREADY_IMPORTED_CODE =
  "provider.account.memory.alreadyImported" as const;

/**
 * The terminal's native sign-in on this machine. Discovery grants no access.
 */
export type ProviderAccountDiscoverResponse =
  | {
      status: "unavailable";
    }
  | {
      status: "ambiguous";
    }
  | {
      status: "matched";
      /**
       * The managed registration.
       */
      providerAccountId: ProviderAccountId;
    }
  | {
      status: "candidate";
      /**
       * The email on the terminal profile.
       */
      email: string;
      /**
       * The provider's workspace or organization identifier.
       */
      orgId: string;
      /**
       * The provider's display name for the workspace.
       */
      orgName?: string;
      /**
       * The subscription name, where reported.
       */
      plan?: string;
    };
/**
 * The wake helper's state on this machine, reported by `daemon.status.read`.
 */
export type ProviderWakeHelperState =
  | {
      state: "installed";
    }
  | {
      state: "turnedOff";
    }
  | {
      state: "missing";
    };
/**
 * What holds the account a removal refused: the sessions whose live runs are on it, or the
 * workflow runs with a step parked waiting on it; at least one is named either way.
 */
export type ProviderAccountInUseDetails =
  | {
      heldBy: "sessions";
      /**
       * The sessions.
       *
       * @minItems 1
       */
      sessionIds: [SessionId, ...SessionId[]];
    }
  | {
      heldBy: "waitingSteps";
      /**
       * The workflow runs.
       *
       * @minItems 1
       */
      workflowRunIds: [WorkflowRunId, ...WorkflowRunId[]];
    };
/**
 * What this request did to the login, independent of any later account changes.
 */
export type ProviderSignOutOutcome = "unchanged" | "uncertain" | "confirmed";
/**
 * The account now current and the sessions the switch is moving.
 */
export type ProviderAccountCurrentUpdateResponse = {
  account?: {
    isDefault?: true;
  };
} & {
  /**
   * The account now current, so it carries the default mark.
   */
  account: ProviderAccount;
  /**
   * The sessions the switch is moving; empty where no session of the provider runs on another
   * account.
   */
  movingSessions: ProviderAccountMovingSession[];
};
/**
 * What happened when the person asked for a reading, independent of the last stored health.
 */
export type ProviderAccountProbeOutcome =
  | "checked"
  | "busy"
  | "held"
  | "unanswered"
  | "unavailable";
/**
 * What a member can ask a workspace owner to do.
 */
export type ProviderWorkspaceEmailKind = "requestIncrease" | "notifyOwner";
/**
 * What the provider confirmed about the workspace email.
 */
export type ProviderWorkspaceEmailOutcome =
  | {
      outcome: "sent";
    }
  | {
      outcome: "cooldownActive";
    };
/**
 * The provider's answer to a confirmed request.
 */
export type ProviderUsageResetOutcome =
  | {
      outcome: "reset";
      /**
       * The remaining count from a new reading, or null if that read did not supply it.
       */
      availableCount: number | null;
    }
  | {
      outcome: "nothingToReset";
    }
  | {
      outcome: "noCredit";
    };
/**
 * The accounts a usage read covers: one account, or every account of one provider.
 */
export type ProviderAccountUsageScope =
  | {
      /**
       * The account.
       */
      accountId: ProviderAccountId;
    }
  | {
      /**
       * The provider.
       */
      provider: ProviderId;
    };
/**
 * How a usage read splits its figures: by calendar day, or by model.
 */
export type ProviderAccountUsageGrouping = "day" | "model";

/**
 * Edits an account's descriptive settings; an omitted member is unchanged. The provider, the
 * credential home, the credential generation and the default mark are not changed here.
 */
export interface ProviderAccountUpdateRequest {
  /**
   * The account.
   */
  accountId: ProviderAccountId;
  /**
   * Renames an account added from a pasted token or API key; refused on any other.
   */
  displayLabel?: string;
  /**
   * How `unknown` is resolved to a declared mode.
   */
  billingMode?: BillingMode;
}
/**
 * The updated account.
 */
export interface ProviderAccountUpdateResponse {
  /**
   * The account.
   */
  account: ProviderAccount;
}
/**
 * Removes one account.
 */
export interface ProviderAccountDeleteRequest {
  /**
   * The account.
   */
  accountId: ProviderAccountId;
}
/**
 * The removed account's id.
 */
export interface ProviderAccountDeleteResponse {
  /**
   * The account.
   */
  accountId: ProviderAccountId;
  /**
   * Always `true`: removal has no partial success, and every refusal is a typed error.
   */
  removed: true;
}
/**
 * The details of a refused destroy of the account's sealed token.
 */
export interface ProviderAccountCredentialDestroyRefusedDetails {
  /**
   * Why the keychain could not be used.
   */
  cause: KeychainRefusalCause;
  /**
   * Present on sign-out, absent on account removal.
   */
  signOutOutcome?: ProviderSignOutOutcome;
}
/**
 * Makes this account its provider's current account, the one the default mark sits on. New
 * sessions on that provider start on it and every running session there not pinned to an
 * account moves to it; no credential is touched.
 */
export interface ProviderAccountCurrentUpdateRequest {
  /**
   * The account.
   */
  accountId: ProviderAccountId;
}
/**
 * A session following the new default between Claude Code turns or between Codex model
 * requests once outstanding answers on its service finish.
 */
export interface ProviderAccountMovingSession {
  /**
   * The session.
   */
  sessionId: SessionId;
}
/**
 * The refused account's own remedy, so the refusal points at the one way back for it: carried by
 * `provider.account.notAuthenticated` where `provider.account.current.update` refuses an account
 * to make current, and by `provider.account.credentialHome.unavailable` where it or
 * `provider.account.register` does.
 */
export interface ProviderAccountRemedyDetails {
  /**
   * The remedy.
   */
  remedy: ProviderCredentialRemedy;
  /**
   * The provider's own reason when its latest check found the login gone.
   */
  providerFailureDetail?: string;
}
/**
 * Checks one account's health now.
 */
export interface ProviderAccountProbeRequest {
  /**
   * The account.
   */
  accountId: ProviderAccountId;
}
/**
 * The account's health as the probe read it.
 */
export interface ProviderAccountProbeResponse {
  /**
   * Whether this check could give an answer.
   */
  outcome: ProviderAccountProbeOutcome;
  /**
   * The provider's next allowed attempt, present while checks are held.
   */
  heldUntil?: WireInstant;
  /**
   * The account.
   */
  accountId: ProviderAccountId;
  /**
   * The health read.
   */
  healthState: ProviderAccountHealthState;
  /**
   * The generation the probe saw; a later rise makes this reading stale.
   */
  credentialGeneration: CredentialGeneration;
}
/**
 * Imports applicable notes for this provider from each installation, skipping completed scopes.
 */
export interface ProviderAccountMemoryImportRequest {
  /**
   * The account.
   */
  accountId: ProviderAccountId;
}
/**
 * The exact sign-in to use for a usage action. The registration must
 * still match when the provider receives the request.
 */
export interface ProviderUsageAccount {
  /**
   * The registered sign-in, including when it is not current.
   */
  accountId: ProviderAccountId;
  /**
   * The generation selected on screen.
   */
  credentialGeneration: CredentialGeneration;
}
/**
 * The person's explicit request to contact the owner on one sign-in.
 */
export interface ProviderWorkspaceEmailRequest {
  /**
   * The payer that received the provider's workspace notice.
   */
  account: ProviderUsageAccount;
  /**
   * The kind of email offered.
   */
  kind: ProviderWorkspaceEmailKind;
}
/**
 * One available usage reset as reported by the provider.
 */
export interface ProviderUsageReset {
  /**
   * The exact identifier to redeem, never a position in the list.
   */
  creditId: string;
  /**
   * The provider's title, omitted where it named none.
   */
  title?: string;
  /**
   * Omitted for an unknown expiration. An explicit null means it never expires.
   */
  expiresAt?: WireInstant | null;
}
/**
 * A deliberate detailed reading. The provider can cap or omit the list independently of the count.
 */
export interface ProviderUsageResets {
  /**
   * How many the provider says are available, including those it did not list.
   */
  availableCount: number;
  /**
   * The available rows, earliest expiration first. Null when details could not be read.
   */
  credits: ProviderUsageReset[] | null;
}
/**
 * One confirmed redemption. Reuse the entire request when retrying after a lost result.
 */
export interface ProviderUsageResetRequest {
  /**
   * The sign-in that offered the reset.
   */
  account: ProviderUsageAccount;
  /**
   * The provider's exact identifier.
   */
  creditId: string;
  /**
   * A fresh UUID for this confirmation.
   */
  idempotencyKey: string;
}
/**
 * Reads each account's tokens and committed charges, including late reports on a plan.
 * The sign-in labels the amount. Only the driver chooses the applicable rate or provider figure.
 */
export interface ProviderAccountUsageListRequest {
  /**
   * The accounts read.
   */
  scope: ProviderAccountUsageScope;
  /**
   * The inclusive start; absent reads from the first recorded turn.
   */
  from?: WireInstant;
  /**
   * The exclusive end; absent reads to now.
   */
  to?: WireInstant;
  /**
   * How the figures split; absent gives one row for the whole range.
   */
  groupBy?: ProviderAccountUsageGrouping;
}
/**
 * One figure: the tokens and what they cost, in whole micro-dollars. `day` is set on a row
 * grouped by day and `model` on a row grouped by model.
 */
export interface ProviderAccountUsageRow {
  /**
   * The calendar day.
   */
  day?: WireDate;
  /**
   * The model, as the provider names it.
   */
  model?: string;
  /**
   * The tokens.
   */
  tokens: number;
  /**
   * The priced requests' cost, null while no request in a nonempty group is priced.
   */
  costUsdMicros: UsdMicros | null;
}
/**
 * One account's spend and token counts in the requested interval.
 */
export interface ProviderAccountUsageSummary {
  /**
   * The account that paid.
   */
  accountId: ProviderAccountId;
  /**
   * How this account pays for its work.
   */
  billingMode: BillingMode;
  /**
   * All committed spend over the interval.
   */
  costUsdMicros: UsdMicros;
  /**
   * All tokens in the interval.
   */
  tokens: number;
  /**
   * Tokens since midnight on this computer.
   */
  todayTokens: number;
  /**
   * Spend since midnight on this computer.
   */
  todayCostUsdMicros: UsdMicros;
  /**
   * Tokens since Monday on this computer.
   */
  thisWeekTokens: number;
  /**
   * Spend since Monday on this computer.
   */
  thisWeekCostUsdMicros: UsdMicros;
}
/**
 * Committed spend for the accounts in one billing mode.
 */
export interface ProviderAccountBillingTotal {
  /**
   * The billing mode whose accounts the total covers.
   */
  billingMode: BillingMode;
  /**
   * Their committed spend over the interval.
   */
  costUsdMicros: UsdMicros;
}
/**
 * The usage rows for the requested range and grouping, with totals from the same reading.
 */
export interface ProviderAccountUsageListResponse {
  /**
   * Each account, including those that have spent nothing.
   */
  accounts: ProviderAccountUsageSummary[];
  /**
   * The committed spend of all accounts together.
   */
  costUsdMicros: UsdMicros;
  /**
   * Their spend split by how it is paid.
   */
  byBillingMode: ProviderAccountBillingTotal[];
  /**
   * Their tokens since local midnight.
   */
  todayTokens: number;
  /**
   * Their committed spend since local midnight.
   */
  todayCostUsdMicros: UsdMicros;
  /**
   * The current window with the highest share used, excluding stale and reset readings.
   */
  tightest: ProviderAccountUsageWindow | null;
  /**
   * The rows.
   */
  rows: ProviderAccountUsageRow[];
}

export {
  validateProviderUsageAccount,
  validateProviderWorkspaceEmailKind,
} from "../../checks/provider/account/methods.js";

/** The methods of {@link PROVIDER_ACCOUNT_METHOD_DESCRIPTORS}, each with its kind. */
export interface ProviderAccountMethodDescriptors {
  readonly "provider.account.discover": {
    readonly method: "provider.account.discover";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.list": {
    readonly method: "provider.account.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.subscribe": {
    readonly method: "provider.account.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.register": {
    readonly method: "provider.account.register";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.update": {
    readonly method: "provider.account.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.delete": {
    readonly method: "provider.account.delete";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.current.update": {
    readonly method: "provider.account.current.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.probe": {
    readonly method: "provider.account.probe";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.credentialHome.reset": {
    readonly method: "provider.account.credentialHome.reset";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.signIn": {
    readonly method: "provider.account.signIn";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.signInCode.submit": {
    readonly method: "provider.account.signInCode.submit";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.signInAttempt.cancel": {
    readonly method: "provider.account.signInAttempt.cancel";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.memory.import": {
    readonly method: "provider.account.memory.import";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.usageResets.list": {
    readonly method: "provider.account.usageResets.list";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.usageResets.redeem": {
    readonly method: "provider.account.usageResets.redeem";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.workspace.notify": {
    readonly method: "provider.account.workspace.notify";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "provider.account.usage.list": {
    readonly method: "provider.account.usage.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link PROVIDER_ACCOUNT_METHOD_DESCRIPTORS}. */
export interface ProviderAccountMethodTypes {
  readonly "provider.account.discover": {
    readonly params: ProviderRequest;
    readonly result: ProviderAccountDiscoverResponse;
  };
  readonly "provider.account.list": {
    readonly params: ProviderAccountListRequest;
    readonly result: ProviderAccountListResponse;
  };
  readonly "provider.account.subscribe": {
    readonly params: EmptyPayload;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: ProviderAccountNotification;
  };
  readonly "provider.account.register": {
    readonly params: ProviderAccountRegisterRequest;
    readonly result: ProviderAccountRegisterResponse;
  };
  readonly "provider.account.update": {
    readonly params: ProviderAccountUpdateRequest;
    readonly result: ProviderAccountUpdateResponse;
  };
  readonly "provider.account.delete": {
    readonly params: ProviderAccountDeleteRequest;
    readonly result: ProviderAccountDeleteResponse;
  };
  readonly "provider.account.current.update": {
    readonly params: ProviderAccountCurrentUpdateRequest;
    readonly result: ProviderAccountCurrentUpdateResponse;
  };
  readonly "provider.account.probe": {
    readonly params: ProviderAccountProbeRequest;
    readonly result: ProviderAccountProbeResponse;
  };
  readonly "provider.account.credentialHome.reset": {
    readonly params: ProviderAccountCredentialHomeResetRequest;
    readonly result: ProviderAccountCredentialHomeResetResponse;
  };
  readonly "provider.account.signIn": {
    readonly params: ProviderAccountSignInRequest;
    readonly result: ProviderAccountSignInResponse;
  };
  readonly "provider.account.signInCode.submit": {
    readonly params: ProviderAccountSignInCodeSubmitRequest;
    readonly result: ProviderAccountSignInCodeSubmitResponse;
  };
  readonly "provider.account.signInAttempt.cancel": {
    readonly params: ProviderAccountSignInAttemptCancelRequest;
    readonly result: ProviderAccountSignInAttemptCancelResponse;
  };
  readonly "provider.account.memory.import": {
    readonly params: ProviderAccountMemoryImportRequest;
    readonly result: ProviderAccountMemoryImportOutcome;
  };
  readonly "provider.account.usageResets.list": {
    readonly params: ProviderUsageAccount;
    readonly result: ProviderUsageResets;
  };
  readonly "provider.account.usageResets.redeem": {
    readonly params: ProviderUsageResetRequest;
    readonly result: ProviderUsageResetOutcome;
  };
  readonly "provider.account.workspace.notify": {
    readonly params: ProviderWorkspaceEmailRequest;
    readonly result: ProviderWorkspaceEmailOutcome;
  };
  readonly "provider.account.usage.list": {
    readonly params: ProviderAccountUsageListRequest;
    readonly result: ProviderAccountUsageListResponse;
  };
}
/** Every `provider.account.*` method: its name, how it answers, and its shapes. */
export const PROVIDER_ACCOUNT_METHOD_DESCRIPTORS: ProviderAccountMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "provider.account.discover": /* @__PURE__ */ Object.freeze({
      method: "provider.account.discover",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.list": /* @__PURE__ */ Object.freeze({
      method: "provider.account.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.subscribe": /* @__PURE__ */ Object.freeze({
      method: "provider.account.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.register": /* @__PURE__ */ Object.freeze({
      method: "provider.account.register",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.update": /* @__PURE__ */ Object.freeze({
      method: "provider.account.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.delete": /* @__PURE__ */ Object.freeze({
      method: "provider.account.delete",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.current.update": /* @__PURE__ */ Object.freeze({
      method: "provider.account.current.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.probe": /* @__PURE__ */ Object.freeze({
      method: "provider.account.probe",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.credentialHome.reset": /* @__PURE__ */ Object.freeze({
      method: "provider.account.credentialHome.reset",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.signIn": /* @__PURE__ */ Object.freeze({
      method: "provider.account.signIn",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.signInCode.submit": /* @__PURE__ */ Object.freeze({
      method: "provider.account.signInCode.submit",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.signInAttempt.cancel": /* @__PURE__ */ Object.freeze({
      method: "provider.account.signInAttempt.cancel",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.memory.import": /* @__PURE__ */ Object.freeze({
      method: "provider.account.memory.import",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.usageResets.list": /* @__PURE__ */ Object.freeze({
      method: "provider.account.usageResets.list",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.usageResets.redeem": /* @__PURE__ */ Object.freeze({
      method: "provider.account.usageResets.redeem",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.workspace.notify": /* @__PURE__ */ Object.freeze({
      method: "provider.account.workspace.notify",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "provider.account.usage.list": /* @__PURE__ */ Object.freeze({
      method: "provider.account.usage.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
