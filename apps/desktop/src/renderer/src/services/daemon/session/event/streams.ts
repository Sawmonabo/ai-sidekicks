// The routing every `daemon.subscribe` stream goes through. The closed set of stream names the app
// opens is `#shared/daemon/streams.ts` (main admits a window's subscription by the generated
// method tables, `WINDOW_METHOD_DESCRIPTORS`); this table says what each of the renderer's streams
// carries. The app's subscribers take their stream names from that module and
// `scenario/subscriptions.fixture.ts` routes by this table, so the fixture answers as the daemon
// would; a second copy would let them drift and deliver nothing to a subscriber, indistinguishable
// from a quiet session.
//
// Only the session log and its two projections carry session events. The machine settings feed
// uses the bridge's own `machineSettings` member. The table and each row are frozen because a
// mutation would re-route every subscription in the renderer.

import { readFrozenRecord } from "#renderer/lib/frozen-record.js";
import {
  ACCOUNT_SIGN_IN_STREAM,
  CONTROL_PLANE_STREAM,
  PORT_SHARE_STREAM,
  AGENT_DEFINITION_STREAM,
  AGENT_LIST_STREAM,
  ATTENTION_STREAM,
  CLOUD_TASK_STREAM,
  PREVIEW_PAGE_STREAM,
  PREVIEW_SCREENCAST_STREAM,
  PREVIEW_SERVER_STREAM,
  BACKUP_NOTICE_STREAM,
  MCP_NOTICE_STREAM,
  PRESENCE_EVENT_STREAM,
  GIT_ACTION_STREAM,
  CHANGE_REQUEST_STREAM,
  DIFF_STREAM,
  REVIEW_NOTE_STREAM,
  DATA_EXPORT_STREAM,
  RETENTION_STREAM,
  RELATED_SESSION_STREAM,
  WORKING_FOLDER_STREAM,
  WORKTREE_COPY_STREAM,
  WORKTREE_SETUP_STREAM,
  PROJECT_CLONE_STREAM,
  PROJECT_LIST_STREAM,
  PROVIDER_ACCOUNT_NOTICE_STREAM,
  PROVIDER_INSTALL_STREAM,
  PROVIDER_UPDATE_STREAM,
  PROVIDER_NOTICE_STREAM,
  RUN_QUEUE_EVENT_STREAM,
  RUN_STATE_EVENT_STREAM,
  RUNNING_COMMAND_STREAM,
  TOOL_CALL_STATUS_STREAM,
  TURN_TASK_STREAM,
  TURN_USAGE_STREAM,
  SESSION_CONTEXT_STREAM,
  SESSION_DRAFT_STREAM,
  SESSION_ATTACHMENT_PREVIEW_STREAM,
  SESSION_EVENT_STREAM,
  SESSION_IMPORT_STREAM,
  SESSION_TRANSFER_STREAM,
  SESSION_MCP_SERVER_STREAM,
  SESSION_PROVIDER_COMMAND_STREAM,
  SESSION_LIST_STREAM,
  VOICE_STATE_STREAM,
  VOICE_CALL_STREAM,
  VOICE_DICTATION_STREAM,
  SKILL_LIST_STREAM,
  TERMINAL_LIST_STREAM,
  TERMINAL_OUTPUT_STREAM,
  WORKFLOW_NOTICE_STREAM,
  type DaemonStream,
  type MACHINE_SETTINGS_STREAM,
} from "#shared/daemon/streams.js";
import { RUN_QUEUE_STREAM_CARRIED_KINDS, RUN_STATE_STREAM_CARRIED_KINDS } from "./stream-kinds.js";

/**
 * A stream that carries a session's whole event log. It lists no kinds because the entire census
 * would pull the taxonomy into the bundle, and a rule that accepts every kind needs no set.
 */
export interface WholeSessionEventStream {
  readonly scope: "whole-session";
}

/** A stream that carries a named projection of the session's kinds. */
export interface NarrowedSessionEventStream {
  readonly scope: "selected-kinds";
  /**
   * This stream's kinds, frozen where they are declared in `stream-kinds.ts`. Typed
   * as strings because a subscriber's event `kind` arrives wire-verbatim.
   */
  readonly carriedKinds: readonly string[];
}

/**
 * A stream whose deliveries are the machine's device list rather than frames. It is a separate
 * scope, not a flag on the narrowed row, because `scenario/subscriptions.fixture.ts` routes on it.
 */
export interface MachinePresenceStream {
  readonly scope: "machine-presence";
}

/**
 * A stream whose deliveries are the machine's live notices: wire-only frames no session log
 * carries, each the consequence of a call such as an edit or a sign-in. The fixture delivers
 * the ones its scripted replies push.
 */
export interface MachineNoticeStream {
  readonly scope: "machine-notices";
}

/**
 * A stream of a session's shells: their list, or one shell's output. It carries no session-event
 * kind; the fixture delivers the shells a scenario scripts.
 */
export interface ShellStream {
  readonly scope: "shell";
}

/** A session's agent list, then each agent as it changes. It carries no session events. */
export interface SessionAgentsStream {
  readonly scope: "session-agents";
}

/**
 * A stream of a session's unsent draft: the draft held now, then each saved change. It carries no
 * session-event kind; the fixture holds no saved draft, so it delivers the empty draft at open.
 */
export interface SessionDraftStream {
  readonly scope: "session-draft";
}

/**
 * A stream the composer reads outside the session log, such as the turn's usage, available
 * skills or running commands.
 */
export interface ComposerOfferStream {
  readonly scope: "composer-offers";
}

/** A session's context reading and live inbox addresses, separate from the session log. */
export interface SessionContextStream {
  readonly scope: "session-context";
}

/** One registered subscription this app opens. */
export type SessionEventStream =
  | WholeSessionEventStream
  | NarrowedSessionEventStream
  | MachinePresenceStream
  | MachineNoticeStream
  | ShellStream
  | SessionAgentsStream
  | SessionDraftStream
  | ComposerOfferStream
  | SessionContextStream
  | { readonly scope: "preview" }
  | { readonly scope: "cloud-tasks" };

/** A stream that delivers the machine's notices. */
export type MachineNoticeStreamName =
  | typeof ACCOUNT_SIGN_IN_STREAM
  | typeof CONTROL_PLANE_STREAM
  | typeof PORT_SHARE_STREAM
  | typeof BACKUP_NOTICE_STREAM
  | typeof MCP_NOTICE_STREAM
  | typeof SESSION_IMPORT_STREAM
  | typeof SESSION_TRANSFER_STREAM
  | typeof PROVIDER_ACCOUNT_NOTICE_STREAM
  | typeof PROVIDER_INSTALL_STREAM
  | typeof PROVIDER_UPDATE_STREAM
  | typeof PROVIDER_NOTICE_STREAM
  | typeof WORKFLOW_NOTICE_STREAM
  | typeof SESSION_LIST_STREAM
  | typeof ATTENTION_STREAM
  | typeof PROJECT_LIST_STREAM
  | typeof GIT_ACTION_STREAM
  | typeof CHANGE_REQUEST_STREAM
  | typeof DIFF_STREAM
  | typeof REVIEW_NOTE_STREAM
  | typeof RETENTION_STREAM
  | typeof DATA_EXPORT_STREAM
  | typeof RELATED_SESSION_STREAM
  | typeof WORKING_FOLDER_STREAM
  | typeof WORKTREE_SETUP_STREAM
  | typeof WORKTREE_COPY_STREAM
  | typeof PROJECT_CLONE_STREAM;

/** One stream this table routes: every daemon stream the app opens but the settings feed. */
export type SessionEventStreamName = Exclude<DaemonStream, typeof MACHINE_SETTINGS_STREAM>;

/**
 * Every stream the app can subscribe to; the one authority on which name routes where. Keyed
 * by name, so a stream without a row, or a row nothing registers, fails the compile.
 */
export const SESSION_EVENT_STREAMS: Readonly<Record<SessionEventStreamName, SessionEventStream>> =
  Object.freeze({
    [PORT_SHARE_STREAM]: Object.freeze({ scope: "machine-notices" } satisfies SessionEventStream),
    [CONTROL_PLANE_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [ACCOUNT_SIGN_IN_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [RETENTION_STREAM]: Object.freeze({ scope: "machine-notices" } satisfies SessionEventStream),
    [DATA_EXPORT_STREAM]: Object.freeze({ scope: "machine-notices" } satisfies SessionEventStream),
    [SESSION_EVENT_STREAM]: Object.freeze({
      scope: "whole-session",
    } satisfies SessionEventStream),
    [RUN_STATE_EVENT_STREAM]: Object.freeze({
      scope: "selected-kinds",
      carriedKinds: RUN_STATE_STREAM_CARRIED_KINDS,
    } satisfies SessionEventStream),
    [RUN_QUEUE_EVENT_STREAM]: Object.freeze({
      scope: "selected-kinds",
      carriedKinds: RUN_QUEUE_STREAM_CARRIED_KINDS,
    } satisfies SessionEventStream),
    [PRESENCE_EVENT_STREAM]: Object.freeze({
      scope: "machine-presence",
    } satisfies SessionEventStream),
    [BACKUP_NOTICE_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [MCP_NOTICE_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [SESSION_TRANSFER_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [SESSION_IMPORT_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [PROVIDER_ACCOUNT_NOTICE_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [PROVIDER_INSTALL_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [PROVIDER_UPDATE_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [PROVIDER_NOTICE_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [WORKFLOW_NOTICE_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [SESSION_LIST_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [ATTENTION_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [PROJECT_LIST_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [DIFF_STREAM]: Object.freeze({ scope: "machine-notices" } satisfies SessionEventStream),
    [CHANGE_REQUEST_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [REVIEW_NOTE_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [GIT_ACTION_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [RELATED_SESSION_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [WORKING_FOLDER_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [WORKTREE_SETUP_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [WORKTREE_COPY_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [PROJECT_CLONE_STREAM]: Object.freeze({
      scope: "machine-notices",
    } satisfies SessionEventStream),
    [TERMINAL_LIST_STREAM]: Object.freeze({
      scope: "shell",
    } satisfies SessionEventStream),
    [TERMINAL_OUTPUT_STREAM]: Object.freeze({
      scope: "shell",
    } satisfies SessionEventStream),
    [AGENT_LIST_STREAM]: Object.freeze({
      scope: "session-agents",
    } satisfies SessionEventStream),
    [SESSION_ATTACHMENT_PREVIEW_STREAM]: Object.freeze({
      scope: "composer-offers",
    } satisfies SessionEventStream),
    [SESSION_DRAFT_STREAM]: Object.freeze({
      scope: "session-draft",
    } satisfies SessionEventStream),
    [AGENT_DEFINITION_STREAM]: Object.freeze({
      scope: "composer-offers",
    } satisfies SessionEventStream),
    [VOICE_STATE_STREAM]: Object.freeze({ scope: "composer-offers" } satisfies SessionEventStream),
    [VOICE_CALL_STREAM]: Object.freeze({ scope: "composer-offers" } satisfies SessionEventStream),
    [VOICE_DICTATION_STREAM]: Object.freeze({
      scope: "composer-offers",
    } satisfies SessionEventStream),
    [SKILL_LIST_STREAM]: Object.freeze({
      scope: "composer-offers",
    } satisfies SessionEventStream),
    [TURN_TASK_STREAM]: Object.freeze({ scope: "composer-offers" } satisfies SessionEventStream),
    [TURN_USAGE_STREAM]: Object.freeze({ scope: "composer-offers" } satisfies SessionEventStream),
    [RUNNING_COMMAND_STREAM]: Object.freeze({
      scope: "composer-offers",
    } satisfies SessionEventStream),
    [TOOL_CALL_STATUS_STREAM]: Object.freeze({
      scope: "composer-offers",
    } satisfies SessionEventStream),
    [SESSION_PROVIDER_COMMAND_STREAM]: Object.freeze({
      scope: "composer-offers",
    } satisfies SessionEventStream),
    [SESSION_MCP_SERVER_STREAM]: Object.freeze({
      scope: "composer-offers",
    } satisfies SessionEventStream),
    [PREVIEW_PAGE_STREAM]: Object.freeze({ scope: "preview" } satisfies SessionEventStream),
    [PREVIEW_SCREENCAST_STREAM]: Object.freeze({ scope: "preview" } satisfies SessionEventStream),
    [PREVIEW_SERVER_STREAM]: Object.freeze({ scope: "preview" } satisfies SessionEventStream),
    [CLOUD_TASK_STREAM]: Object.freeze({
      scope: "cloud-tasks",
    } satisfies SessionEventStream),
    [SESSION_CONTEXT_STREAM]: Object.freeze({
      scope: "session-context",
    } satisfies SessionEventStream),
  });

/** The registered stream this subscription name is, or `undefined` if it is not one. */
export function sessionEventStreamFor(subscriptionName: string): SessionEventStream | undefined {
  return readFrozenRecord(SESSION_EVENT_STREAMS, subscriptionName);
}

/**
 * Whether a subscriber that named `subscriptionName` hears an event of this kind.
 *
 * A registered stream delivers what its row carries and any other name is an event type that
 * delivers only itself. A name that is neither, such as a typo, matches nothing, as with the
 * daemon. The presence, notice, shell, agent, draft, composer and context streams carry no
 * session-event kind.
 */
export function subscriptionDeliversEventKind(
  subscriptionName: string,
  eventKind: string,
): boolean {
  const stream = sessionEventStreamFor(subscriptionName);
  if (stream === undefined) {
    return eventKind === subscriptionName;
  }
  if (stream.scope === "whole-session") {
    return true;
  }
  return stream.scope === "selected-kinds" && stream.carriedKinds.includes(eventKind);
}
