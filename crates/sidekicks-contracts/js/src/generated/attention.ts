// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The attention projection (machine-wide, whole on every emission) and the `attention.*` methods: banner settling, seen marking, and delivery beyond this machine.

import type { WireInstant } from "./internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "./jsonrpc/streaming.js";
import type { KeychainRefusalCause } from "./keychain.js";
import type { MachineId } from "./machine/id.js";
import type { EmailDigestSettings, NotificationKind } from "./machine/settings.js";
import type { EmptyPayload } from "./method-descriptor.js";
import type { Place } from "./place.js";
import type { ProviderId } from "./provider/id.js";
import type { PushCollapseId } from "./push.js";
import type { EventCursor, SessionId } from "./session/id.js";
import type { WorkflowNodeId } from "./workflow/definition/document.js";
import type { WorkflowRunId } from "./workflow/run/id.js";

/** HPKE application context for an encrypted push, in UTF-8. */
export const PUSH_INFO = "sidekicks.push.v1" as const;

/** The X-Wing encapsulated key preceding the authenticated ciphertext. */
export const PUSH_ENCAPSULATED_KEY_BYTES = 1120 as const;

/** These 32-byte tags and the two moment bounds fit in the visible Web Push. */
export const WEB_PUSH_ACTIVE_WAIT_LIMIT = 32 as const;

/**
 * The longest id an attention entry carries: its own, its moment's, its run's and its source
 * event's. The daemon mints each of them.
 */
export const ATTENTION_ID_MAX_LEN = 256 as const;

/** The longest mail password or web address the daemon accepts. */
export const ATTENTION_DELIVERY_SECRET_MAX_LEN = 8192 as const;

/** Remove the prefix through the last @ and non-directory characters before lowercasing. */
export const MAIL_DOMAIN_FILTER_PATTERN = "^[\\s\\S]*@|[^a-zA-Z0-9.-]" as const;

/** Microsoft mail hosts and subdomains, with ASCII case and optional trailing dots. */
export const MICROSOFT_MAIL_HOST_PATTERN =
  "(?:^|\\.)(?:[Oo][Ff][Ff][Ii][Cc][Ee]365|[Oo][Uu][Tt][Ll][Oo][Oo][Kk]|[Hh][Oo][Tt][Mm][Aa][Ii][Ll])\\.[Cc][Oo][Mm]\\.*$" as const;

/** Every attention trigger; a client never invents one. */
export const ATTENTION_TRIGGERS = [
  "pendingApproval",
  "pendingInput",
  "runCompleted",
  "runFailed",
  "requestUpdated",
  "workflowNotify",
  "providerBuild",
] as const;

/** Every attention severity. */
export const ATTENTION_SEVERITIES = ["actionable", "informational"] as const;

/** Every banner state, for the main process's poster, which posts only pending entries. */
export const ATTENTION_BANNER_STATES = ["pending", "posted", "withheld", "withdrawn"] as const;

/**
 * Every web-address state, for the send and the status line that counts what stays
 * undelivered.
 */
export const ATTENTION_WEB_ADDRESS_STATES = ["pending", "delivered", "undelivered"] as const;

/**
 * Every attention trigger: pending approval or user input, run completion, run failure, a
 * workflow's Notify step, and a provider's new build. The set is closed.
 */
export type AttentionTrigger =
  | "pendingApproval"
  | "pendingInput"
  | "runCompleted"
  | "runFailed"
  | "requestUpdated"
  | "workflowNotify"
  | "providerBuild";
/**
 * The two severities: `actionable` attention blocks on the person, `informational` does not. A
 * client renders the two differently.
 */
export type AttentionSeverity = "actionable" | "informational";
/**
 * The triggers of a run's or session's own moment: every trigger but a Notify step's.
 */
export type AttentionMomentTrigger =
  | "pendingApproval"
  | "pendingInput"
  | "runCompleted"
  | "runFailed"
  | "requestUpdated";
/**
 * A banner state main settles a `pending` entry to; settling back to `pending` is refused.
 */
export type AttentionBannerSettledState = "posted" | "withheld" | "withdrawn";
/**
 * What became of an entry's operating-system banner, absent until the daemon decides it. The
 * daemon writes `withheld` when a switch or a mute keeps the entry from raising one, and `pending`
 * otherwise; main posts only a `pending` entry and settles it once, so no banner is posted twice.
 */
export type AttentionBannerState = "pending" | "posted" | "withheld" | "withdrawn";
/**
 * Where an entry's message to the person's web address stands.
 */
export type AttentionWebAddressState = "pending" | "delivered" | "undelivered";
/**
 * One attention entry.
 */
export type AttentionItem =
  | {
      /**
       * The entry.
       */
      id: string;
      /**
       * The session or run and the state it is in, so a later state replaces the
       * operating-system banner in place: `run:<runId>`, `workflowRun:<workflowRunId>`,
       * `plan:<planId>` or `session:<sessionId>`, and for a Notify step, which is also its
       * entry's id, `notify:` and 32 hex digits of the BLAKE3 hash of its run, node and
       * execution index. A provider's build, also its entry's id, is `providerBuild:` and 32
       * hex digits of the BLAKE3 hash of the installation and build. A push derives a 32-character
       * collapse id from the machine and this moment.
       */
      momentId: string;
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The run, on a run-scoped entry.
       */
      runId?: string;
      /**
       * The workflow run this moment opens, even when its agent has a run of its own.
       */
      workflowRunId?: WorkflowRunId;
      /**
       * What raised it.
       */
      trigger: AttentionMomentTrigger;
      /**
       * Whether it blocks on the person.
       */
      severity: AttentionSeverity;
      /**
       * Never present: only a Notify step's entry names a step.
       */
      stepId?: never;
      /**
       * The name the entry leads with.
       */
      displayName: string;
      /**
       * What follows the name: `Waiting on you`, `Finished`, `Failed`, or a notice.
       */
      stateWord: string;
      /**
       * The canonical event that triggered the entry.
       */
      sourceEventId: string;
      /**
       * When the entry was made.
       */
      createdAt: WireInstant;
      /**
       * Set once the state that produced the entry resolves; absent means outstanding.
       */
      resolvedAt?: WireInstant;
      /**
       * What became of its banner; absent until the daemon decides it, and main posts only
       * `pending`.
       */
      bannerState?: AttentionBannerState;
      /**
       * Where its message to the web address stands; present exactly when it is sent there.
       */
      webAddressState?: AttentionWebAddressState;
      /**
       * How many sends it took; present exactly with `webAddressState`.
       */
      webAddressAttemptCount?: number;
      /**
       * The one seen-or-unseen fact the daemon keeps, which the session's row reads too.
       */
      seen: boolean;
    }
  | {
      /**
       * The entry.
       */
      id: string;
      /**
       * The session or run and the state it is in, so a later state replaces the
       * operating-system banner in place: `run:<runId>`, `workflowRun:<workflowRunId>`,
       * `plan:<planId>` or `session:<sessionId>`, and for a Notify step, which is also its
       * entry's id, `notify:` and 32 hex digits of the BLAKE3 hash of its run, node and
       * execution index. A provider's build, also its entry's id, is `providerBuild:` and 32
       * hex digits of the BLAKE3 hash of the installation and build. A push derives a 32-character
       * collapse id from the machine and this moment.
       */
      momentId: string;
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The run.
       */
      runId: WorkflowRunId;
      /**
       * Always `workflowNotify`.
       */
      trigger: "workflowNotify";
      /**
       * Always `informational`.
       */
      severity: "informational";
      /**
       * The Notify node.
       */
      stepId: WorkflowNodeId;
      /**
       * The name the entry leads with.
       */
      displayName: string;
      /**
       * What follows the name: `Waiting on you`, `Finished`, `Failed`, or a notice.
       */
      stateWord: string;
      /**
       * The canonical event that triggered the entry.
       */
      sourceEventId: string;
      /**
       * When the entry was made.
       */
      createdAt: WireInstant;
      /**
       * Set once the state that produced the entry resolves; absent means outstanding.
       */
      resolvedAt?: WireInstant;
      /**
       * What became of its banner; absent until the daemon decides it, and main posts only
       * `pending`.
       */
      bannerState?: AttentionBannerState;
      /**
       * Where its message to the web address stands; present exactly when it is sent there.
       */
      webAddressState?: AttentionWebAddressState;
      /**
       * How many sends it took; present exactly with `webAddressState`.
       */
      webAddressAttemptCount?: number;
      /**
       * The one seen-or-unseen fact the daemon keeps, which the session's row reads too.
       */
      seen: boolean;
    }
  | {
      /**
       * The entry, the same as its moment id.
       */
      id: string;
      /**
       * `providerBuild:` and 32 hex digits of the BLAKE3 hash of the installation and build.
       */
      momentId: string;
      /**
       * Always `providerBuild`.
       */
      trigger: "providerBuild";
      /**
       * Always `informational`.
       */
      severity: "informational";
      /**
       * The provider's name.
       */
      displayName: string;
      /**
       * What follows the name: `updated · <from> → <to>`, or `<to> available`.
       */
      stateWord: string;
      /**
       * The build.
       */
      providerBuild: AttentionProviderBuild;
      /**
       * When the build was recorded.
       */
      createdAt: WireInstant;
      /**
       * Always `withheld`: no banner is raised for it.
       */
      bannerState: "withheld";
    };
/**
 * The authenticated JSON inside one sealed push. A device groups its notifications
 * by machine and replaces the one with the same collapse id.
 */
export type PushNotice =
  | {
      type: "show";
      /**
       * The machine that owns the moment.
       */
      machineId: MachineId;
      /**
       * Its name when there is more than one machine.
       */
      machineName?: string;
      /**
       * The session to open.
       */
      sessionId: SessionId;
      /**
       * The workflow run to open, when present.
       */
      workflowRunId?: WorkflowRunId;
      /**
       * The platform replacement tag.
       */
      collapseId: PushCollapseId;
      /**
       * The attention moment on this machine.
       */
      momentId: string;
      /**
       * The public session or run name.
       */
      displayName: string;
      /**
       * The public state or the Notify step's message.
       */
      stateWord: string;
      /**
       * The recipient's notification kind.
       */
      kind: NotificationKind;
      /**
       * Web Push always displays a notice alongside any withdrawals.
       */
      web?: WebPushUpdate;
      /**
       * Unresolved actionable items on this machine, if enabled.
       */
      waitingCount?: number;
      /**
       * When the moment was raised.
       */
      at: WireInstant;
    }
  | {
      type: "withdraw";
      /**
       * The machine that owns the moment.
       */
      machineId: MachineId;
      /**
       * The platform replacement tag.
       */
      collapseId: PushCollapseId;
      /**
       * The attention moment on this machine.
       */
      momentId: string;
      /**
       * Unresolved actionable items on this machine, if enabled.
       */
      waitingCount?: number;
    };
/**
 * Where the desktop sends an eligible banner.
 */
export type BannerDelivery = "desktop" | "service" | "unavailable";
/**
 * How far an `attention.subscribe` that names a session narrows the projection.
 */
export type AttentionSubscribeScope = "run" | "session";
/**
 * Which part of the email the server refused.
 */
export type AttentionDeliveryRefusalStage = "address" | "message";
/**
 * A key in the mail server directory.
 */
export type MailDomain = string;
/**
 * Whether this mailbox has a usable Microsoft sign-in.
 */
export type AttentionMailSignIn = "signedOut" | "signedIn" | "refused";
/**
 * Whether the Microsoft sign-in succeeded.
 */
export type AttentionMailSignInOutcome = "success" | "failure";
/**
 * Why the sign-in did not finish.
 */
export type AttentionMailSignInReason =
  | "canceled"
  | "expired"
  | "differentAccount"
  | "failed"
  | "locked"
  | "unavailable";
/**
 * The two ways a moment leaves the machine.
 */
export type AttentionDeliveryChannel = "webAddress" | "emailDigest";
/**
 * How one delivery attempt ended.
 */
export type AttentionDeliveryResult =
  | "delivered"
  | "refused"
  | "unreachable"
  | "timedOut"
  | "signInRefused"
  | "notEncrypted"
  | "storeUnavailable";
/**
 * Why a channel's secret could not be used: the keychain is locked or cannot be opened, or the web
 * address is saved with a signing secret that is missing or damaged. The email digest never reads
 * `secretMissing` or `secretDamaged`, since a missing mail password is
 * `attention.delivery.notConfigured`.
 */
export type AttentionDeliveryStoreUnavailableCause =
  | "locked"
  | "unavailable"
  | "secretMissing"
  | "secretDamaged";
/**
 * Only the selected mailbox's credential status, never the password or token.
 */
export type AttentionMailCredentials =
  | {
      state: "read";
      /**
       * The Microsoft sign-in status for this mailbox.
       */
      signIn: AttentionMailSignIn;
      /**
       * Whether a password is saved for this recipient, server, port and user name.
       */
      passwordSaved: boolean;
    }
  | {
      state: "unavailable";
      /**
       * Why the service could not check this mailbox's credentials.
       */
      cause: KeychainRefusalCause;
    }
  | {
      state: "mailboxChanged";
    }
  | {
      state: "settingsUnavailable";
    };
/**
 * The public part of a saved address. A refused read proves nothing about whether it exists.
 */
export type AttentionWebAddressReading =
  | {
      state: "saved";
      /**
       * The saved address as `scheme://host`, without the port, path or query.
       */
      host: string;
    }
  | {
      state: "empty";
    }
  | {
      state: "unavailable";
      /**
       * Why the service could not check for a saved address.
       */
      cause: KeychainRefusalCause;
    };
/**
 * What the web address last did, independently of access to the address itself.
 */
export type AttentionWebAddressDelivery = {
  lastOutcome?: {
    [k: string]: unknown | undefined;
  };
} & {
  /**
   * The address reading from the credential store.
   */
  address: AttentionWebAddressReading;
  /**
   * Its last attempt, or `null`.
   */
  lastOutcome: AttentionDeliveryOutcome | null;
};
/**
 * What the email digest last did; the mail password is never sent.
 */
export type AttentionEmailDigestDelivery = {
  lastOutcome?: {
    [k: string]: unknown | undefined;
  };
} & {
  /**
   * The current credential reading for this mailbox.
   */
  credentials: AttentionMailCredentials;
  /**
   * Domains and aliases the service already knows how to reach.
   */
  knownMailDomains: MailDomain[];
  /**
   * Domains and aliases that use Microsoft sign-in.
   */
  microsoftMailDomains: MailDomain[];
  /**
   * Its last attempt, or `null`.
   */
  lastOutcome: AttentionDeliveryOutcome | null;
};
/**
 * What a channel still needs before it can send.
 */
export type AttentionDeliveryMissing =
  | "address"
  | "mailServer"
  | "signIn"
  | "password"
  | "mailboxChanged";

/**
 * A provider's new build: the build its command moved from and to, with the address of the
 * provider's own release notes for the new build, or a build only available, with neither.
 * Versions are as the command printed them, never ordered.
 */
export interface AttentionProviderBuild {
  /**
   * The provider.
   */
  provider: ProviderId;
  /**
   * The installation's place on Windows, absent on a single-place system.
   */
  place?: Place;
  /**
   * The build the command moved from; absent on a build only available.
   */
  fromVersion?: string;
  /**
   * The new build.
   */
  toVersion: string;
  /**
   * The provider's official release notes for the new build; present exactly with
   * `fromVersion`.
   */
  releaseNotesAddress?: string;
}
/**
 * All waiting tags in one interval of the machine's ASCII moment ids.
 * An omitted bound extends to the corresponding end of the order.
 */
export interface WebPushWaits {
  /**
   * Exclusive lower bound.
   */
  after?: string;
  /**
   * Inclusive upper bound.
   */
  through?: string;
  /**
   * The same tags the browser uses for live and pushed cards.
   *
   * @maxItems 32
   */
  collapseIds: PushCollapseId[];
}
/**
 * The sending machine's ordering and withdrawal evidence for one web recipient.
 */
export interface WebPushUpdate {
  /**
   * First decision for this visible notice.
   */
  decision: number;
  /**
   * Machine attention version at the read of the badge and active waits.
   */
  version: number;
  /**
   * Withdrawal evidence, independent of the optional badge count.
   */
  waits: WebPushWaits;
}
/**
 * A banner that passed the shared quiet and mute rules, before device switches.
 */
export interface DeviceBanner {
  /**
   * Machine attention version at the first decision, shared with push delivery.
   */
  decision: number;
  /**
   * The entry carrying the words and destination.
   */
  entryId: string;
  /**
   * The same platform tag as a push from this machine.
   */
  collapseId: PushCollapseId;
  /**
   * The switch to apply on the device.
   */
  kind: NotificationKind;
}
/**
 * The whole projection, as every emission of `attention.subscribe` carries it.
 */
export interface AttentionProjection {
  /**
   * Every entry.
   */
  items: AttentionItem[];
  /**
   * Decisions for a connected device's whole-machine subscription. Each window
   * lists its candidates in priority order. Only the first enabled kind posts.
   */
  deviceBanners?: DeviceBanner[][];
  /**
   * Machine attention version of a linked device's whole projection, even if empty.
   */
  deviceVersion?: number;
  /**
   * Whether a desktop on this machine is handling banners, for the login task.
   */
  hasBannerPoster?: boolean;
  /**
   * How the elected desktop posts. Absent on every other subscription.
   */
  bannerDelivery?: BannerDelivery;
}
/**
 * `attention.subscribe`: with no session named, the whole projection across every session and
 * workflow run; naming a session narrows it to that session's entries, or by `scope`. `runId`
 * is present exactly when `scope` is `run`, so a run read never widens to every run, and a
 * `scope` needs a session.
 */
export interface AttentionSubscribeRequest {
  /**
   * Requests the single local desktop role that posts and settles machine-wide banners.
   */
  bannerPoster?: boolean;
  /**
   * The session to narrow to.
   */
  sessionId?: SessionId;
  /**
   * How far to narrow, present only with `sessionId`; absent reads the run entries and the
   * aggregate together.
   */
  scope?: AttentionSubscribeScope;
  /**
   * The run, present exactly when `scope` is `run`.
   */
  runId?: string;
}
/**
 * `attention.banner.settle`: main's record of what became of a `pending` entry's banner. Only this
 * machine's main sends it: the daemon answers `{}` and changes nothing for a settle from another
 * device or for an entry that has left `pending`.
 */
export interface AttentionBannerSettleRequest {
  /**
   * The entry.
   */
  entryId: string;
  /**
   * What became of its banner.
   */
  state: AttentionBannerSettledState;
}
/**
 * What `attention.seen.update` marks seen: a session, or one workflow run in it, which keeps its
 * own seen fact.
 */
export interface AttentionSeenSubject {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The workflow run in it, when the run was seen rather than the session.
   */
  runId?: WorkflowRunId;
}
/**
 * `attention.seen.update`: marks a subject seen, so its finished and failed entries stop reading
 * as unseen, in the notifications list and on the session's row alike. Opening the session, or a
 * workflow run in it, sends it.
 */
export interface AttentionSeenUpdateRequest {
  /**
   * What was seen.
   */
  subject: AttentionSeenSubject;
}
/**
 * The browser address for a new sign-in and where to follow its completion.
 */
export interface AttentionMailAccountSignInResponse {
  /**
   * The sign-in page.
   */
  authorizationUrl: string;
  /**
   * Follow the service's log from here so a fast reply is never lost.
   */
  afterCursor: EventCursor;
}
/**
 * The end of one sign-in attempt. No token or account identifier leaves the service.
 */
export interface AttentionMailAccountSignInCompletedPayload {
  /**
   * Whether the account was saved.
   */
  outcome: AttentionMailSignInOutcome;
  /**
   * Why it was not saved.
   */
  reason?: AttentionMailSignInReason;
}
/**
 * A channel's last attempt. `httpStatus` is the address's answer, `null` where it gave none;
 * `cause` is present exactly on a `storeUnavailable` attempt; `undelivered` counts the messages
 * given up on since the last delivery.
 */
export interface AttentionDeliveryOutcome {
  /**
   * When.
   */
  at: WireInstant;
  /**
   * How it ended.
   */
  result: AttentionDeliveryResult;
  /**
   * Why the secret could not be used, on a `storeUnavailable` attempt alone.
   */
  cause?: AttentionDeliveryStoreUnavailableCause;
  /**
   * What the mail server refused. A web address never carries this.
   */
  stage?: AttentionDeliveryRefusalStage;
  /**
   * The rejected SMTP exchange's three-digit reply, without the server's text.
   */
  smtpCode?: number;
  /**
   * The address's HTTP status, or `null`.
   */
  httpStatus: number | null;
  /**
   * Messages given up on since the last delivery.
   */
  undelivered: number;
}
/**
 * The account that the person reviewed for listing or removing a password.
 */
export interface AttentionMailboxRequest {
  /**
   * Only the recipient and transport fields are compared.
   */
  expected: EmailDigestSettings;
}
/**
 * What each channel last did.
 */
export interface AttentionDeliveryListResponse {
  /**
   * The web address.
   */
  webAddress: AttentionWebAddressDelivery;
  /**
   * The email digest.
   */
  emailDigest: AttentionEmailDigestDelivery;
}
/**
 * `attention.delivery.test`: sends one test message on a channel.
 */
export interface AttentionDeliveryTestRequest {
  /**
   * The channel.
   */
  channel: AttentionDeliveryChannel;
}
/**
 * How the test ended.
 */
export interface AttentionDeliveryTestResponse {
  /**
   * The attempt.
   */
  outcome: AttentionDeliveryOutcome;
}
/**
 * `attention.mailPassword.update`: saves the mail account's password. Write-only: it is sealed and
 * never sent back.
 */
export interface AttentionMailPasswordUpdateRequest {
  /**
   * The recipient and transport reviewed before entering the password.
   */
  expected: EmailDigestSettings;
  /**
   * The password.
   */
  password: string;
}
/**
 * `attention.webAddress.update`: saves the web address, a secret because chat services put their
 * token in it. Text that is not an `http` or `https` address with a host is refused and nothing
 * is saved.
 */
export interface AttentionWebAddressUpdateRequest {
  /**
   * The address, with an `http` or `https` scheme and a host.
   */
  address: string;
}
/**
 * The saved address's scheme and host, and the signing secret the receiver checks each message
 * with: minted by the first save and shown this once, `null` on every later save.
 */
export interface AttentionWebAddressUpdateResponse {
  /**
   * The saved address's scheme and host.
   */
  host: string;
  /**
   * The signing secret, or `null`.
   */
  signingSecret: string | null;
}
/**
 * A new signing secret, shown this once; the old one stops verifying at once.
 */
export interface AttentionWebAddressSecretRotateResponse {
  /**
   * The secret.
   */
  signingSecret: string;
}
/**
 * The `attention.delivery.storeUnavailable` refusal's details: why the keychain holding the
 * delivery secrets could not be used.
 */
export interface AttentionDeliveryStoreUnavailableDetails {
  /**
   * Why.
   */
  cause: KeychainRefusalCause;
}
/**
 * The `attention.delivery.notConfigured` refusal's details.
 */
export interface AttentionDeliveryNotConfiguredDetails {
  /**
   * What is missing.
   */
  missing: AttentionDeliveryMissing;
}

export {
  validateAttentionMailAccountSignInCompletedPayload,
  validateAttentionMailSignInOutcome,
  validateAttentionMailSignInReason,
  validatePushNotice,
  validateWebPushUpdate,
  validateWebPushWaits,
} from "./checks/attention.js";

/** The methods of {@link ATTENTION_METHOD_DESCRIPTORS}, each with its kind. */
export interface AttentionMethodDescriptors {
  readonly "attention.subscribe": {
    readonly method: "attention.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.banner.settle": {
    readonly method: "attention.banner.settle";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.seen.update": {
    readonly method: "attention.seen.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.delivery.list": {
    readonly method: "attention.delivery.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.delivery.test": {
    readonly method: "attention.delivery.test";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.mailPassword.update": {
    readonly method: "attention.mailPassword.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.mailPassword.delete": {
    readonly method: "attention.mailPassword.delete";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.mailAccount.signIn": {
    readonly method: "attention.mailAccount.signIn";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.mailAccount.signOut": {
    readonly method: "attention.mailAccount.signOut";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.webAddress.update": {
    readonly method: "attention.webAddress.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.webAddress.secret.rotate": {
    readonly method: "attention.webAddress.secret.rotate";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "attention.webAddress.delete": {
    readonly method: "attention.webAddress.delete";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link ATTENTION_METHOD_DESCRIPTORS}. */
export interface AttentionMethodTypes {
  readonly "attention.subscribe": {
    readonly params: AttentionSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: AttentionProjection;
  };
  readonly "attention.banner.settle": {
    readonly params: AttentionBannerSettleRequest;
    readonly result: EmptyPayload;
  };
  readonly "attention.seen.update": {
    readonly params: AttentionSeenUpdateRequest;
    readonly result: EmptyPayload;
  };
  readonly "attention.delivery.list": {
    readonly params: AttentionMailboxRequest;
    readonly result: AttentionDeliveryListResponse;
  };
  readonly "attention.delivery.test": {
    readonly params: AttentionDeliveryTestRequest;
    readonly result: AttentionDeliveryTestResponse;
  };
  readonly "attention.mailPassword.update": {
    readonly params: AttentionMailPasswordUpdateRequest;
    readonly result: EmptyPayload;
  };
  readonly "attention.mailPassword.delete": {
    readonly params: AttentionMailboxRequest;
    readonly result: EmptyPayload;
  };
  readonly "attention.mailAccount.signIn": {
    readonly params: EmptyPayload;
    readonly result: AttentionMailAccountSignInResponse;
  };
  readonly "attention.mailAccount.signOut": {
    readonly params: EmptyPayload;
    readonly result: EmptyPayload;
  };
  readonly "attention.webAddress.update": {
    readonly params: AttentionWebAddressUpdateRequest;
    readonly result: AttentionWebAddressUpdateResponse;
  };
  readonly "attention.webAddress.secret.rotate": {
    readonly params: EmptyPayload;
    readonly result: AttentionWebAddressSecretRotateResponse;
  };
  readonly "attention.webAddress.delete": {
    readonly params: EmptyPayload;
    readonly result: EmptyPayload;
  };
}
/** The `attention.*` methods. */
export const ATTENTION_METHOD_DESCRIPTORS: AttentionMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "attention.subscribe": /* @__PURE__ */ Object.freeze({
      method: "attention.subscribe",
      procedureType: "subscription",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.banner.settle": /* @__PURE__ */ Object.freeze({
      method: "attention.banner.settle",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.seen.update": /* @__PURE__ */ Object.freeze({
      method: "attention.seen.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.delivery.list": /* @__PURE__ */ Object.freeze({
      method: "attention.delivery.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.delivery.test": /* @__PURE__ */ Object.freeze({
      method: "attention.delivery.test",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.mailPassword.update": /* @__PURE__ */ Object.freeze({
      method: "attention.mailPassword.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.mailPassword.delete": /* @__PURE__ */ Object.freeze({
      method: "attention.mailPassword.delete",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.mailAccount.signIn": /* @__PURE__ */ Object.freeze({
      method: "attention.mailAccount.signIn",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.mailAccount.signOut": /* @__PURE__ */ Object.freeze({
      method: "attention.mailAccount.signOut",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.webAddress.update": /* @__PURE__ */ Object.freeze({
      method: "attention.webAddress.update",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.webAddress.secret.rotate": /* @__PURE__ */ Object.freeze({
      method: "attention.webAddress.secret.rotate",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "attention.webAddress.delete": /* @__PURE__ */ Object.freeze({
      method: "attention.webAddress.delete",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  });
