// The daemon methods a window reaches through the client helper, each typed by its generated
// table: the renderer's `callDaemon` takes a request and serves a reply as the method's types. A
// method's shape is stated once, by the generated tables; this module names the tables a window
// reaches and keys each method by its generated name.
//
// The calls and the streams are split by each descriptor's `procedureType`:
// `DAEMON_METHOD_BINDINGS` holds the queries and mutations, and `DaemonStreamMethod` names the
// subscriptions, which have no reply to bind and which `streams.ts` names. What only main sends is
// not here: the daemon's stop and restart, which go through main's supervisor; the app's
// diagnostics, which main redacts and rate-limits; the local settings, which main relays to
// each window; the presence heartbeat, which main sends for the app; and a write to a shell, which
// a window's pane types through the client's one queue for that shell.

import { MACHINE_SETTINGS_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/machine/settings";
import { MACHINE_EDITOR_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/machine/editor";
import {
  PREVIEW_PORT_METHOD_DESCRIPTORS,
  type PreviewPortMethodDescriptors,
  type PreviewPortMethodTypes,
} from "@ai-sidekicks/contracts/preview/port";
import {
  RELAY_METHOD_DESCRIPTORS,
  type RelayMethodDescriptors,
  type RelayMethodTypes,
} from "@ai-sidekicks/contracts/relay";
import {
  ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS,
  type AccountSignInMethodDescriptors,
  type AccountSignInMethodTypes,
} from "@ai-sidekicks/contracts/account/sign-in";
import {
  CONTROL_PLANE_METHOD_DESCRIPTORS,
  type ControlPlaneMethodDescriptors,
  type ControlPlaneMethodTypes,
  type DeviceControlPlaneMethodTypes,
  type LinkComparison,
  type StartedLink,
} from "@ai-sidekicks/contracts/device";
import type { MachineMethodTypes } from "@ai-sidekicks/contracts/machine/registration";
import {
  AGENT_METHOD_DESCRIPTORS,
  type AgentMethodDescriptors,
  type AgentMethodTypes,
} from "@ai-sidekicks/contracts/agent/methods";
import {
  APPROVAL_METHOD_DESCRIPTORS,
  type ApprovalMethodDescriptors,
  type ApprovalMethodTypes,
} from "@ai-sidekicks/contracts/approval";
import {
  ARTIFACT_METHOD_DESCRIPTORS,
  type ArtifactMethodDescriptors,
  type ArtifactMethodTypes,
} from "@ai-sidekicks/contracts/artifacts/methods";
import {
  ATTENTION_METHOD_DESCRIPTORS,
  type AttentionMethodDescriptors,
  type AttentionMethodTypes,
} from "@ai-sidekicks/contracts/attention";
import {
  CALLBACK_TOOL_METHOD_DESCRIPTORS,
  type CallbackToolMethodDescriptors,
  type CallbackToolMethodTypes,
} from "@ai-sidekicks/contracts/callback-tool";
import {
  CLOUD_METHOD_DESCRIPTORS,
  type CloudMethodDescriptors,
  type CloudMethodTypes,
} from "@ai-sidekicks/contracts/cloud";
import {
  TURN_METHOD_DESCRIPTORS,
  type TurnMethodDescriptors,
  type TurnMethodTypes,
} from "@ai-sidekicks/contracts/turn";
import {
  COMMAND_METHOD_DESCRIPTORS,
  type CommandMethodDescriptors,
  type CommandMethodTypes,
} from "@ai-sidekicks/contracts/command";
import {
  TOOL_CALL_STATUS_METHOD_DESCRIPTORS,
  type ToolCallStatusMethodDescriptors,
  type ToolCallStatusMethodTypes,
} from "@ai-sidekicks/contracts/tool-call-status";
import {
  DAEMON_CONFIG_METHOD_DESCRIPTORS,
  type DaemonConfigMethodDescriptors,
  type DaemonConfigMethodTypes,
} from "@ai-sidekicks/contracts/daemon/config";
import {
  DAEMON_DATA_METHOD_DESCRIPTORS,
  type DaemonDataMethodDescriptors,
  type DaemonDataMethodTypes,
} from "@ai-sidekicks/contracts/daemon/data";
import {
  DAEMON_RETENTION_METHOD_DESCRIPTORS,
  type DaemonRetentionMethodDescriptors,
  type DaemonRetentionMethodTypes,
} from "@ai-sidekicks/contracts/daemon/retention";
import {
  DAEMON_STATUS_METHOD_DESCRIPTORS,
  type DaemonStatusMethodDescriptors,
  type DaemonStatusMethodTypes,
} from "@ai-sidekicks/contracts/daemon/status";
import {
  GIT_METHOD_DESCRIPTORS,
  type GitMethodDescriptors,
  type GitMethodTypes,
} from "@ai-sidekicks/contracts/git/methods";
import {
  HIGHLIGHT_METHOD_DESCRIPTORS,
  type HighlightMethodDescriptors,
  type HighlightMethodTypes,
} from "@ai-sidekicks/contracts/highlight";
import {
  MCP_EVENT_METHOD_DESCRIPTORS,
  type McpEventMethodDescriptors,
  type McpEventMethodTypes,
} from "@ai-sidekicks/contracts/mcp/event";
import {
  MCP_METHOD_DESCRIPTORS,
  type McpMethodDescriptors,
  type McpMethodTypes,
} from "@ai-sidekicks/contracts/mcp/governance";
import {
  ORCHESTRATION_METHOD_DESCRIPTORS,
  type OrchestrationMethodDescriptors,
  type OrchestrationMethodTypes,
} from "@ai-sidekicks/contracts/orchestration";
import {
  PLUGIN_METHOD_DESCRIPTORS,
  type PluginMethodDescriptors,
  type PluginMethodTypes,
} from "@ai-sidekicks/contracts/plugin";
import {
  PRESENCE_METHOD_DESCRIPTORS,
  type PresenceMethodDescriptors,
  type PresenceMethodTypes,
} from "@ai-sidekicks/contracts/presence";
import {
  PROVIDER_ACCOUNT_METHOD_DESCRIPTORS,
  type ProviderAccountMethodDescriptors,
  type ProviderAccountMethodTypes,
} from "@ai-sidekicks/contracts/provider/account/methods";
import {
  PROVIDER_DRIVER_METHOD_DESCRIPTORS,
  type ProviderDriverMethodDescriptors,
  type ProviderDriverMethodTypes,
} from "@ai-sidekicks/contracts/provider/driver/methods";
import {
  PROVIDER_INSTALL_METHOD_DESCRIPTORS,
  type ProviderInstallMethodDescriptors,
  type ProviderInstallMethodTypes,
} from "@ai-sidekicks/contracts/provider/install";
import {
  PROVIDER_METHOD_DESCRIPTORS,
  type ProviderMethodDescriptors,
  type ProviderMethodTypes,
} from "@ai-sidekicks/contracts/provider/settings";
import {
  PLAN_METHOD_DESCRIPTORS,
  type PlanMethodDescriptors,
  type PlanMethodTypes,
} from "@ai-sidekicks/contracts/plan";
import {
  QUESTION_METHOD_DESCRIPTORS,
  type QuestionMethodDescriptors,
  type QuestionMethodTypes,
} from "@ai-sidekicks/contracts/question";
import {
  REPO_METHOD_DESCRIPTORS,
  type RepoMethodDescriptors,
  type RepoMethodTypes,
} from "@ai-sidekicks/contracts/repo/methods";
import {
  REVIEW_NOTE_METHOD_DESCRIPTORS,
  type ReviewNoteMethodDescriptors,
  type ReviewNoteMethodTypes,
} from "@ai-sidekicks/contracts/review-note";
import {
  RUN_CONTROL_METHOD_DESCRIPTORS,
  type RunControlMethodDescriptors,
  type RunControlMethodTypes,
} from "@ai-sidekicks/contracts/run/control";
import {
  SESSION_CONTROL_METHOD_DESCRIPTORS,
  type SessionControlMethodDescriptors,
  type SessionControlMethodTypes,
} from "@ai-sidekicks/contracts/session/controls/methods";
import {
  SESSION_DIRECTORY_METHOD_DESCRIPTORS,
  type SessionDirectoryMethodDescriptors,
  type SessionDirectoryMethodTypes,
} from "@ai-sidekicks/contracts/session/directory";
import {
  SESSION_DRAFT_METHOD_DESCRIPTORS,
  type SessionDraftMethodDescriptors,
  type SessionDraftMethodTypes,
} from "@ai-sidekicks/contracts/session/draft";
import {
  SESSION_GOAL_METHOD_DESCRIPTORS,
  type SessionGoalMethodDescriptors,
  type SessionGoalMethodTypes,
} from "@ai-sidekicks/contracts/session/goal";
import {
  SESSION_GROUP_METHOD_DESCRIPTORS,
  type SessionGroupMethodDescriptors,
  type SessionGroupMethodTypes,
} from "@ai-sidekicks/contracts/session/groups";
import {
  SESSION_IMPORT_METHOD_DESCRIPTORS,
  type SessionImportMethodDescriptors,
  type SessionImportMethodTypes,
} from "@ai-sidekicks/contracts/provider/import";
import {
  SESSION_INSPECTOR_METHOD_DESCRIPTORS,
  type SessionInspectorMethodDescriptors,
  type SessionInspectorMethodTypes,
} from "@ai-sidekicks/contracts/session/inspector";
import {
  SESSION_LINK_METHOD_DESCRIPTORS,
  type SessionLinkMethodDescriptors,
  type SessionLinkMethodTypes,
} from "@ai-sidekicks/contracts/session/links";
import {
  SESSION_METHOD_DESCRIPTORS,
  type SessionMethodDescriptors,
  type SessionMethodTypes,
} from "@ai-sidekicks/contracts/session/methods";
import {
  SESSION_RESTORE_METHOD_DESCRIPTORS,
  type SessionRestoreMethodDescriptors,
  type SessionRestoreMethodTypes,
} from "@ai-sidekicks/contracts/session/restore";
import {
  SESSION_TAG_METHOD_DESCRIPTORS,
  type SessionTagMethodDescriptors,
  type SessionTagMethodTypes,
} from "@ai-sidekicks/contracts/session/tags";
import {
  SESSION_TRANSFER_METHOD_DESCRIPTORS,
  type SessionTransferMethodDescriptors,
  type SessionTransferMethodTypes,
} from "@ai-sidekicks/contracts/session/transfer";
import {
  SKILL_METHOD_DESCRIPTORS,
  type SkillMethodDescriptors,
  type SkillMethodTypes,
} from "@ai-sidekicks/contracts/skill";
import {
  TERMINAL_CONTROL_METHOD_DESCRIPTORS,
  TERMINAL_METHOD_DESCRIPTORS,
  type TerminalControlMethodDescriptors,
  type TerminalControlMethodTypes,
  type TerminalMethodDescriptors,
  type TerminalMethodTypes,
} from "@ai-sidekicks/contracts/terminal";
import {
  VOICE_METHOD_DESCRIPTORS,
  type VoiceMethodDescriptors,
  type VoiceMethodTypes,
} from "@ai-sidekicks/contracts/voice";
import {
  TRANSCRIPT_METHOD_DESCRIPTORS,
  type TranscriptMethodDescriptors,
  type TranscriptMethodTypes,
} from "@ai-sidekicks/contracts/transcript/methods";
import {
  WORKFLOW_DEFINITION_METHOD_DESCRIPTORS,
  type WorkflowDefinitionMethodDescriptors,
  type WorkflowDefinitionMethodTypes,
} from "@ai-sidekicks/contracts/workflow/definition/methods";
import {
  WORKFLOW_KEPT_VALUE_METHOD_DESCRIPTORS,
  type WorkflowKeptValueMethodDescriptors,
  type WorkflowKeptValueMethodTypes,
} from "@ai-sidekicks/contracts/workflow/kept-values";
import {
  WORKFLOW_KIND_METHOD_DESCRIPTORS,
  type WorkflowKindMethodDescriptors,
  type WorkflowKindMethodTypes,
} from "@ai-sidekicks/contracts/workflow/kind";
import {
  WORKFLOW_RUN_CONTROL_METHOD_DESCRIPTORS,
  type WorkflowRunControlMethodDescriptors,
  type WorkflowRunControlMethodTypes,
} from "@ai-sidekicks/contracts/workflow/run/control";
import {
  WORKFLOW_RUN_RECORD_METHOD_DESCRIPTORS,
  type WorkflowRunRecordMethodDescriptors,
  type WorkflowRunRecordMethodTypes,
} from "@ai-sidekicks/contracts/workflow/run/records";
import {
  WORKFLOW_STEP_METHOD_DESCRIPTORS,
  type WorkflowStepMethodDescriptors,
  type WorkflowStepMethodTypes,
} from "@ai-sidekicks/contracts/workflow/run/step/methods";
import {
  WORKFLOW_SECRET_METHOD_DESCRIPTORS,
  type WorkflowSecretMethodDescriptors,
  type WorkflowSecretMethodTypes,
} from "@ai-sidekicks/contracts/workflow/secret";
import {
  WORKFLOW_SUBSCRIPTION_METHOD_DESCRIPTORS,
  type WorkflowSubscriptionMethodDescriptors,
  type WorkflowSubscriptionMethodTypes,
} from "@ai-sidekicks/contracts/workflow/subscription";

import {
  DAEMON_BACKUP_METHOD_DESCRIPTORS,
  type DaemonBackupMethodDescriptors,
  type DaemonBackupMethodTypes,
} from "@ai-sidekicks/contracts/daemon/backup";
import {
  BROWSER_METHOD_DESCRIPTORS,
  type BrowserMethodDescriptors,
  type BrowserMethodTypes,
} from "@ai-sidekicks/contracts/browser";
import {
  PREVIEW_METHOD_DESCRIPTORS,
  type PreviewMethodDescriptors,
  type PreviewMethodTypes,
} from "@ai-sidekicks/contracts/preview/methods";

// Main alone chooses an export destination and supervises the erase.
type WindowDataMethods = "daemon.dataExport.subscribe" | "daemon.dataExport.cancel";

// Only main posts a banner and can settle it.
const { "attention.banner.settle": _settleBanner, ...WINDOW_ATTENTION_METHOD_DESCRIPTORS } =
  ATTENTION_METHOD_DESCRIPTORS;

// Devices manages sign-in and passkeys. Sign-out and deletion stay on the command line.
type WindowSignInMethods = Extract<
  keyof AccountSignInMethodTypes,
  `account.signIn${string}` | "account.passkey.list" | "account.passkey.remove"
>;

type PortShareMethod = Extract<keyof PreviewPortMethodTypes, `preview.portShare.${string}`>;

type WindowApprovalMethod =
  | "approval.list"
  | "approval.resolve"
  | "approval.rule.list"
  | "approval.rule.revoke"
  | "approval.denial.override";

const WINDOW_APPROVAL_METHOD_DESCRIPTORS: Pick<ApprovalMethodDescriptors, WindowApprovalMethod> = {
  "approval.list": APPROVAL_METHOD_DESCRIPTORS["approval.list"],
  "approval.resolve": APPROVAL_METHOD_DESCRIPTORS["approval.resolve"],
  "approval.rule.list": APPROVAL_METHOD_DESCRIPTORS["approval.rule.list"],
  "approval.rule.revoke": APPROVAL_METHOD_DESCRIPTORS["approval.rule.revoke"],
  "approval.denial.override": APPROVAL_METHOD_DESCRIPTORS["approval.denial.override"],
};

/** Every generated method table a window reaches, merged and keyed by each method's wire name. */
type WindowMethodTables = DaemonBackupMethodDescriptors &
  BrowserMethodDescriptors &
  PreviewMethodDescriptors &
  Pick<AccountSignInMethodDescriptors, WindowSignInMethods> &
  AgentMethodDescriptors &
  typeof WINDOW_APPROVAL_METHOD_DESCRIPTORS &
  ArtifactMethodDescriptors &
  Omit<AttentionMethodDescriptors, "attention.banner.settle"> &
  CallbackToolMethodDescriptors &
  CloudMethodDescriptors &
  ControlPlaneMethodDescriptors &
  Pick<PreviewPortMethodDescriptors, PortShareMethod> &
  Pick<RelayMethodDescriptors, "relay.reconnect"> &
  TurnMethodDescriptors &
  CommandMethodDescriptors &
  ToolCallStatusMethodDescriptors &
  DaemonConfigMethodDescriptors &
  Pick<DaemonDataMethodDescriptors, WindowDataMethods> &
  DaemonRetentionMethodDescriptors &
  DaemonStatusMethodDescriptors &
  GitMethodDescriptors &
  HighlightMethodDescriptors &
  McpEventMethodDescriptors &
  McpMethodDescriptors &
  OrchestrationMethodDescriptors &
  PlanMethodDescriptors &
  PluginMethodDescriptors &
  Omit<PresenceMethodDescriptors, "presence.heartbeat.send"> &
  ProviderAccountMethodDescriptors &
  ProviderDriverMethodDescriptors &
  ProviderInstallMethodDescriptors &
  ProviderMethodDescriptors &
  QuestionMethodDescriptors &
  Omit<RepoMethodDescriptors, "machine.folder.nativePath"> &
  ReviewNoteMethodDescriptors &
  RunControlMethodDescriptors &
  SessionControlMethodDescriptors &
  SessionDirectoryMethodDescriptors &
  SessionDraftMethodDescriptors &
  SessionGoalMethodDescriptors &
  SessionGroupMethodDescriptors &
  SessionImportMethodDescriptors &
  SessionInspectorMethodDescriptors &
  SessionLinkMethodDescriptors &
  SessionMethodDescriptors &
  SessionRestoreMethodDescriptors &
  SessionTagMethodDescriptors &
  SessionTransferMethodDescriptors &
  VoiceMethodDescriptors &
  SkillMethodDescriptors &
  TerminalControlMethodDescriptors &
  Omit<TerminalMethodDescriptors, "terminal.write"> &
  TranscriptMethodDescriptors &
  WorkflowDefinitionMethodDescriptors &
  WorkflowKeptValueMethodDescriptors &
  WorkflowKindMethodDescriptors &
  WorkflowRunControlMethodDescriptors &
  WorkflowRunRecordMethodDescriptors &
  WorkflowStepMethodDescriptors &
  WorkflowSecretMethodDescriptors &
  WorkflowSubscriptionMethodDescriptors;

/** The params, result and emission types of every method a window reaches, by its wire name. */
export type WindowMethodTypes = DaemonBackupMethodTypes &
  BrowserMethodTypes &
  PreviewMethodTypes &
  Pick<AccountSignInMethodTypes, WindowSignInMethods> &
  AgentMethodTypes &
  Pick<ApprovalMethodTypes, WindowApprovalMethod> &
  ArtifactMethodTypes &
  Omit<AttentionMethodTypes, "attention.banner.settle"> &
  CallbackToolMethodTypes &
  CloudMethodTypes &
  ControlPlaneMethodTypes &
  Pick<PreviewPortMethodTypes, PortShareMethod> &
  Pick<RelayMethodTypes, "relay.reconnect"> &
  TurnMethodTypes &
  CommandMethodTypes &
  ToolCallStatusMethodTypes &
  DaemonConfigMethodTypes &
  Pick<DaemonDataMethodTypes, WindowDataMethods> &
  DaemonRetentionMethodTypes &
  DaemonStatusMethodTypes &
  GitMethodTypes &
  HighlightMethodTypes &
  McpEventMethodTypes &
  McpMethodTypes &
  OrchestrationMethodTypes &
  PlanMethodTypes &
  PluginMethodTypes &
  Omit<PresenceMethodTypes, "presence.heartbeat.send"> &
  ProviderAccountMethodTypes &
  ProviderDriverMethodTypes &
  ProviderInstallMethodTypes &
  ProviderMethodTypes &
  QuestionMethodTypes &
  Omit<RepoMethodTypes, "machine.folder.nativePath"> &
  ReviewNoteMethodTypes &
  RunControlMethodTypes &
  SessionControlMethodTypes &
  SessionDirectoryMethodTypes &
  SessionDraftMethodTypes &
  SessionGoalMethodTypes &
  SessionGroupMethodTypes &
  SessionImportMethodTypes &
  SessionInspectorMethodTypes &
  SessionLinkMethodTypes &
  SessionMethodTypes &
  SessionRestoreMethodTypes &
  SessionTagMethodTypes &
  SessionTransferMethodTypes &
  VoiceMethodTypes &
  SkillMethodTypes &
  TerminalControlMethodTypes &
  Omit<TerminalMethodTypes, "terminal.write"> &
  TranscriptMethodTypes &
  WorkflowDefinitionMethodTypes &
  WorkflowKeptValueMethodTypes &
  WorkflowKindMethodTypes &
  WorkflowRunControlMethodTypes &
  WorkflowRunRecordMethodTypes &
  WorkflowStepMethodTypes &
  WorkflowSecretMethodTypes &
  WorkflowSubscriptionMethodTypes;

// Only main resolves a held file reference for a native editor or Explorer.
const { "machine.folder.nativePath": _nativePath, ...WINDOW_REPO_METHOD_DESCRIPTORS } =
  REPO_METHOD_DESCRIPTORS;

// A window's writes to a shell go through the client's one queue for that shell, never as a call.
const { "terminal.write": _shellWrite, ...WINDOW_TERMINAL_METHOD_DESCRIPTORS } =
  TERMINAL_METHOD_DESCRIPTORS;

/** What is read of any one method's generated descriptor without knowing which method it is. */
export interface WindowMethodDescriptor {
  readonly method: string;
  readonly procedureType: "query" | "mutation" | "subscription";
  readonly mutating: boolean;
  readonly keyed: boolean;
  readonly takesCallSlot: boolean;
}

/** One daemon query or mutation a window calls, by its wire name. */
export type RegisteredDaemonMethod = {
  [MethodName in keyof WindowMethodTables]: WindowMethodTables[MethodName] extends {
    readonly procedureType: "subscription";
  }
    ? never
    : MethodName;
}[keyof WindowMethodTables];

/** One daemon subscription a window opens, by its wire name. */
export type DaemonStreamMethod = Exclude<keyof WindowMethodTables, RegisteredDaemonMethod>;

/** The request one daemon method takes, as its generated table states it. */
export type DaemonParams<MethodName extends RegisteredDaemonMethod> =
  WindowMethodTypes[MethodName]["params"];

/** The reply one daemon method serves, as its generated table states it. */
export type DaemonResult<MethodName extends RegisteredDaemonMethod> =
  WindowMethodTypes[MethodName]["result"];

/**
 * Pairing details stay local. Other calls return the hosted result. The request
 * selects the permitted names; neither hosted table is callable by the window.
 */
export type ControlPlaneResult<Procedure extends DaemonParams<"controlPlane.call">["procedure"]> =
  Procedure extends "device.link.start"
    ? StartedLink
    : Procedure extends "device.link.read"
      ? LinkComparison
      : (DeviceControlPlaneMethodTypes & MachineMethodTypes)[Procedure]["result"];

/** Each callable method's generated descriptor: its name, its kind and whether it mutates. */
export type DaemonMethodBindings = Pick<WindowMethodTables, RegisteredDaemonMethod>;

/** The request one subscription is opened with, as its generated table states it. */
export type DaemonStreamRequest<StreamMethod extends DaemonStreamMethod> =
  WindowMethodTypes[StreamMethod]["params"];

/** One value a subscription delivers, as its generated table states it. */
export type DaemonStreamEmission<StreamMethod extends DaemonStreamMethod> =
  (WindowMethodTypes[StreamMethod] & { readonly emission: unknown })["emission"];

/**
 * Every generated method a window calls or opens, merged and frozen: the one list main's helper
 * holds a window's requests to and the calls below are bound from.
 */
export const WINDOW_METHOD_DESCRIPTORS: Readonly<Record<string, WindowMethodDescriptor>> =
  Object.freeze({
    ...DAEMON_BACKUP_METHOD_DESCRIPTORS,
    ...BROWSER_METHOD_DESCRIPTORS,
    ...PREVIEW_METHOD_DESCRIPTORS,
    "account.passkey.list": ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS["account.passkey.list"],
    "account.passkey.remove": ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS["account.passkey.remove"],
    "account.signIn": ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS["account.signIn"],
    "account.signIn.link": ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS["account.signIn.link"],
    "account.signIn.subscribe": ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS["account.signIn.subscribe"],
    "account.signInCode.submit": ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS["account.signInCode.submit"],
    "account.signInAttempt.cancel":
      ACCOUNT_SIGN_IN_METHOD_DESCRIPTORS["account.signInAttempt.cancel"],
    ...AGENT_METHOD_DESCRIPTORS,
    ...WINDOW_APPROVAL_METHOD_DESCRIPTORS,
    ...ARTIFACT_METHOD_DESCRIPTORS,
    ...WINDOW_ATTENTION_METHOD_DESCRIPTORS,
    ...CALLBACK_TOOL_METHOD_DESCRIPTORS,
    ...CLOUD_METHOD_DESCRIPTORS,
    ...CONTROL_PLANE_METHOD_DESCRIPTORS,
    "relay.reconnect": RELAY_METHOD_DESCRIPTORS["relay.reconnect"],
    "preview.portShare.subscribe": PREVIEW_PORT_METHOD_DESCRIPTORS["preview.portShare.subscribe"],
    "preview.portShare.add": PREVIEW_PORT_METHOD_DESCRIPTORS["preview.portShare.add"],
    "preview.portShare.remove": PREVIEW_PORT_METHOD_DESCRIPTORS["preview.portShare.remove"],
    ...TURN_METHOD_DESCRIPTORS,
    ...COMMAND_METHOD_DESCRIPTORS,
    ...TOOL_CALL_STATUS_METHOD_DESCRIPTORS,
    ...DAEMON_CONFIG_METHOD_DESCRIPTORS,
    "daemon.dataExport.subscribe": DAEMON_DATA_METHOD_DESCRIPTORS["daemon.dataExport.subscribe"],
    "daemon.dataExport.cancel": DAEMON_DATA_METHOD_DESCRIPTORS["daemon.dataExport.cancel"],
    ...DAEMON_RETENTION_METHOD_DESCRIPTORS,
    ...DAEMON_STATUS_METHOD_DESCRIPTORS,
    ...GIT_METHOD_DESCRIPTORS,
    ...HIGHLIGHT_METHOD_DESCRIPTORS,
    ...MCP_EVENT_METHOD_DESCRIPTORS,
    ...MCP_METHOD_DESCRIPTORS,
    ...ORCHESTRATION_METHOD_DESCRIPTORS,
    ...PLAN_METHOD_DESCRIPTORS,
    ...PLUGIN_METHOD_DESCRIPTORS,
    "presence.read": PRESENCE_METHOD_DESCRIPTORS["presence.read"],
    "presence.subscribe": PRESENCE_METHOD_DESCRIPTORS["presence.subscribe"],
    ...PROVIDER_ACCOUNT_METHOD_DESCRIPTORS,
    ...PROVIDER_DRIVER_METHOD_DESCRIPTORS,
    ...PROVIDER_INSTALL_METHOD_DESCRIPTORS,
    ...PROVIDER_METHOD_DESCRIPTORS,
    ...QUESTION_METHOD_DESCRIPTORS,
    ...WINDOW_REPO_METHOD_DESCRIPTORS,
    ...REVIEW_NOTE_METHOD_DESCRIPTORS,
    ...RUN_CONTROL_METHOD_DESCRIPTORS,
    ...SESSION_CONTROL_METHOD_DESCRIPTORS,
    ...SESSION_DIRECTORY_METHOD_DESCRIPTORS,
    ...SESSION_DRAFT_METHOD_DESCRIPTORS,
    ...SESSION_GOAL_METHOD_DESCRIPTORS,
    ...SESSION_GROUP_METHOD_DESCRIPTORS,
    ...SESSION_IMPORT_METHOD_DESCRIPTORS,
    ...SESSION_INSPECTOR_METHOD_DESCRIPTORS,
    ...SESSION_LINK_METHOD_DESCRIPTORS,
    ...SESSION_METHOD_DESCRIPTORS,
    ...SESSION_RESTORE_METHOD_DESCRIPTORS,
    ...SESSION_TAG_METHOD_DESCRIPTORS,
    ...SESSION_TRANSFER_METHOD_DESCRIPTORS,
    ...VOICE_METHOD_DESCRIPTORS,
    ...SKILL_METHOD_DESCRIPTORS,
    ...TERMINAL_CONTROL_METHOD_DESCRIPTORS,
    ...WINDOW_TERMINAL_METHOD_DESCRIPTORS,
    ...TRANSCRIPT_METHOD_DESCRIPTORS,
    ...WORKFLOW_DEFINITION_METHOD_DESCRIPTORS,
    ...WORKFLOW_KEPT_VALUE_METHOD_DESCRIPTORS,
    ...WORKFLOW_KIND_METHOD_DESCRIPTORS,
    ...WORKFLOW_RUN_CONTROL_METHOD_DESCRIPTORS,
    ...WORKFLOW_RUN_RECORD_METHOD_DESCRIPTORS,
    ...WORKFLOW_STEP_METHOD_DESCRIPTORS,
    ...WORKFLOW_SECRET_METHOD_DESCRIPTORS,
    ...WORKFLOW_SUBSCRIPTION_METHOD_DESCRIPTORS,
  });

/** Only a remote port reads the target's machine settings and installed editors. */
export const REMOTE_MACHINE_METHODS: Readonly<Record<string, WindowMethodDescriptor>> =
  Object.freeze({
    ...MACHINE_SETTINGS_METHOD_DESCRIPTORS,
    ...MACHINE_EDITOR_METHOD_DESCRIPTORS,
  });

/** The method-to-descriptor table of every query and mutation a window calls, frozen. */
export const DAEMON_METHOD_BINDINGS: DaemonMethodBindings =
  bindCallableMethods(WINDOW_METHOD_DESCRIPTORS);

/**
 * The descriptor for one method name known only at runtime, or `undefined` for a name no window
 * calls. Typed callers can index the table directly.
 */
export function daemonMethodBindingFor(
  method: string,
): DaemonMethodBindings[RegisteredDaemonMethod] | undefined {
  return Object.hasOwn(DAEMON_METHOD_BINDINGS, method)
    ? DAEMON_METHOD_BINDINGS[method as RegisteredDaemonMethod]
    : undefined;
}

/** Text generation, for example, uses a mutation procedure but makes no durable change. */
export function canAbandonDaemonCall(method: string): boolean {
  return (daemonMethodBindingFor(method) ?? REMOTE_MACHINE_METHODS[method])?.mutating === false;
}

// The merged tables arrive as an argument, so the subscriptions dropped from them are not kept in a
// second table beside the generated ones.
function bindCallableMethods(
  windowMethodTables: Readonly<Record<string, WindowMethodDescriptor>>,
): DaemonMethodBindings {
  // The one cast narrows `Object.fromEntries`' string-keyed record to the mapped type; each entry
  // is the descriptor its own method's table holds.
  return Object.freeze(
    Object.fromEntries(
      Object.entries(windowMethodTables).filter(
        ([, descriptor]) => descriptor.procedureType !== "subscription",
      ),
    ) as DaemonMethodBindings,
  );
}
