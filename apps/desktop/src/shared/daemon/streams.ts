// The daemon subscriptions the app opens, closed. The renderer's
// `services/daemon/session/event/streams.ts` routes each one, and the preload and main name the
// machine settings feed from here.
//
// The names are written as strings so the sandboxed preload loads none of the generated checks;
// each is checked against the generated method tables, so it must be one of their subscriptions:
// a window's, or for the machine settings feed, which only main opens, the settings table.

import type { MachineSettingsMethodDescriptors } from "@ai-sidekicks/contracts/machine/settings";

import type { DaemonStreamMethod } from "./method-bindings.js";

/** `Name`, which must be a subscription of the generated tables or the declaration fails. */
type Subscription<Name extends DaemonStreamMethod> = Name;

/** This computer's hosted sign-in, including attempts started on the command line. */
export const ACCOUNT_SIGN_IN_STREAM: Subscription<"account.signIn.subscribe"> =
  "account.signIn.subscribe";

/** The ports this computer shares with linked devices. */
export const PORT_SHARE_STREAM: Subscription<"preview.portShare.subscribe"> =
  "preview.portShare.subscribe";

/** The signed-in account's device list, ending after one reading when access is off. */
export const CONTROL_PLANE_STREAM: Subscription<"controlPlane.subscribe"> =
  "controlPlane.subscribe";

/** The two retention periods, on opening and after a change. */
export const RETENTION_STREAM: Subscription<"daemon.retention.subscribe"> =
  "daemon.retention.subscribe";

/** A single export job, through its terminal progress report. */
export const DATA_EXPORT_STREAM: Subscription<"daemon.dataExport.subscribe"> =
  "daemon.dataExport.subscribe";

/** The open Preview pages and the active tab in a session. */
export const PREVIEW_PAGE_STREAM: Subscription<"preview.page.subscribe"> = "preview.page.subscribe";
/** The picture and device actions for one remote Preview or site sign-in page. */
export const PREVIEW_SCREENCAST_STREAM: Subscription<"preview.screencast.subscribe"> =
  "preview.screencast.subscribe";
/** The development servers a session can open in Preview. */
export const PREVIEW_SERVER_STREAM: Subscription<"preview.devServer.subscribe"> =
  "preview.devServer.subscribe";

/** The subscription name for a session's whole event stream. */
export const SESSION_EVENT_STREAM: Subscription<"session.event.subscribe"> =
  "session.event.subscribe";

/** The subscription name for a session's runs and each run's state changes. */
export const RUN_STATE_EVENT_STREAM: Subscription<"agent.run.subscribe"> = "agent.run.subscribe";

/** The subscription name for a session's queued items. */
export const RUN_QUEUE_EVENT_STREAM: Subscription<"agent.queueItem.subscribe"> =
  "agent.queueItem.subscribe";

/** The subscription name for the devices connected to this machine; it belongs to the machine. */
export const PRESENCE_EVENT_STREAM: Subscription<"presence.subscribe"> = "presence.subscribe";

/** A backup outcome was recorded and the list may have changed. */
export const BACKUP_NOTICE_STREAM: Subscription<"daemon.backup.subscribe"> =
  "daemon.backup.subscribe";

/** The subscription name for the machine's MCP binding edits and governance events. */
export const MCP_NOTICE_STREAM: Subscription<"mcp.subscribe"> = "mcp.subscribe";

/** The subscription name for the machine's provider-account registry changes. */
export const PROVIDER_ACCOUNT_NOTICE_STREAM: Subscription<"provider.account.subscribe"> =
  "provider.account.subscribe";

/** Counts and the last settled result for one provider's import. */
export const SESSION_IMPORT_STREAM: Subscription<"session.import.subscribe"> =
  "session.import.subscribe";

/** The source session's latest move or copy, including its settlement. */
export const SESSION_TRANSFER_STREAM: Subscription<"session.transfer.subscribe"> =
  "session.transfer.subscribe";

/** A single provider installation, scoped to the command's place. */
export const PROVIDER_INSTALL_STREAM: Subscription<"provider.install.subscribe"> =
  "provider.install.subscribe";
/** A single provider command's update progress in its place. */
export const PROVIDER_UPDATE_STREAM: Subscription<"provider.installUpdate.subscribe"> =
  "provider.installUpdate.subscribe";

/** The subscription name for the machine's providers: each one's whole section as it changes. */
export const PROVIDER_NOTICE_STREAM: Subscription<"provider.subscribe"> = "provider.subscribe";

/** The subscription name for the machine's workflow runs, steps, schedules and start hold. */
export const WORKFLOW_NOTICE_STREAM: Subscription<"workflow.subscribe"> = "workflow.subscribe";

/** The subscription name for the sessions on this machine: the list, then each change to it. */
export const SESSION_LIST_STREAM: Subscription<"session.subscribe"> = "session.subscribe";

/** The current attention items across the machine or within the requested session. */
export const ATTENTION_STREAM: Subscription<"attention.subscribe"> = "attention.subscribe";

/** The subscription name for the machine's projects: the whole list, then again on each change. */
export const PROJECT_LIST_STREAM: Subscription<"project.subscribe"> = "project.subscribe";

/** The complete command list for one Git action, including a retry. */
export const GIT_ACTION_STREAM: Subscription<"git.action.subscribe"> = "git.action.subscribe";

/** The immutable comparison whose patches this Review is paging. */
export const DIFF_STREAM: Subscription<"git.diff.subscribe"> = "git.diff.subscribe";

/** The branch's requests at the depth the open comparison needs. */
export const CHANGE_REQUEST_STREAM: Subscription<"git.changeRequest.subscribe"> =
  "git.changeRequest.subscribe";

/** Every held note in the session, including stranded notes. */
export const REVIEW_NOTE_STREAM: Subscription<"session.reviewNote.subscribe"> =
  "session.reviewNote.subscribe";

/** The ranked sessions linked to the open session. */
export const RELATED_SESSION_STREAM: Subscription<"session.relatedSession.subscribe"> =
  "session.relatedSession.subscribe";

/** A checkout changed under a session. */
export const WORKING_FOLDER_STREAM: Subscription<"session.workingFolder.subscribe"> =
  "session.workingFolder.subscribe";

/** The live setup card for a new worktree. */
export const WORKTREE_SETUP_STREAM: Subscription<"worktree.setup.subscribe"> =
  "worktree.setup.subscribe";

/** Cross-volume copies in progress during worktree removal or restoration. */
export const WORKTREE_COPY_STREAM: Subscription<"worktree.copy.subscribe"> =
  "worktree.copy.subscribe";

/** The full state of one project's clone, including progress and any question awaiting an answer. */
export const PROJECT_CLONE_STREAM: Subscription<"project.clone.subscribe"> =
  "project.clone.subscribe";

/** The subscription name for a session's shells: the whole list, then again on each change. */
export const TERMINAL_LIST_STREAM: Subscription<"terminal.subscribe"> = "terminal.subscribe";

/** The subscription name for a session's agents: the list, then each agent as it changes. */
export const AGENT_LIST_STREAM: Subscription<"agent.subscribe"> = "agent.subscribe";

/** The subscription name for one shell's output: its scrollback window, then what it writes. */
export const TERMINAL_OUTPUT_STREAM: Subscription<"terminal.output.subscribe"> =
  "terminal.output.subscribe";

/** One draft pick before the session exists, discarded when the stream closes. */
export const SESSION_ATTACHMENT_PREVIEW_STREAM: Subscription<"session.attachment.preview"> =
  "session.attachment.preview";

/** The subscription name for a session's unsent draft: the draft held now, then each change. */
export const SESSION_DRAFT_STREAM: Subscription<"session.draft.subscribe"> =
  "session.draft.subscribe";

/** The session's own commands and working tool-server prompts, even between turns. */
export const SESSION_PROVIDER_COMMAND_STREAM: Subscription<"session.providerCommand.subscribe"> =
  "session.providerCommand.subscribe";

/** A session's tool servers' subscription name: the whole list, then again on each change. */
export const SESSION_MCP_SERVER_STREAM: Subscription<"session.mcpServer.subscribe"> =
  "session.mcpServer.subscribe";

/** The session's latest context reading and live inbox addresses. */
export const SESSION_CONTEXT_STREAM: Subscription<"session.context.subscribe"> =
  "session.context.subscribe";

/** The session's cloud tasks as a whole, on opening and on every change. */
export const CLOUD_TASK_STREAM: Subscription<"cloud.task.subscribe"> = "cloud.task.subscribe";

/** A live registry watch or the one-shot owner of a saved agent result. */
export const AGENT_DEFINITION_STREAM: Subscription<"agent.definition.subscribe"> =
  "agent.definition.subscribe";

/** The subscription name for the machine's skills: the whole list again on each change. */
export const SKILL_LIST_STREAM: Subscription<"skill.subscribe"> = "skill.subscribe";

/** Words from one recording and its final result. */
export const VOICE_DICTATION_STREAM: Subscription<"voice.dictation.subscribe"> =
  "voice.dictation.subscribe";

/** The live call and its transcripts. */
export const VOICE_CALL_STREAM: Subscription<"voice.call.subscribe"> = "voice.call.subscribe";

/** Which conversation is accepting voice on this machine. */
export const VOICE_STATE_STREAM: Subscription<"voice.state.subscribe"> = "voice.state.subscribe";
/** A turn’s cumulative token count. */
export const TURN_USAGE_STREAM: Subscription<"agent.turn.usage.subscribe"> =
  "agent.turn.usage.subscribe";

/** A turn’s complete task list, in the agent's order. */
export const TURN_TASK_STREAM: Subscription<"agent.turn.task.subscribe"> =
  "agent.turn.task.subscribe";

/** The subscription name for a session's running commands: the whole set, then its output. */
export const RUNNING_COMMAND_STREAM: Subscription<"agent.command.subscribe"> =
  "agent.command.subscribe";

/** The latest status of each running tool call in a session. */
export const TOOL_CALL_STATUS_STREAM: Subscription<"agent.toolCall.status.subscribe"> =
  "agent.toolCall.status.subscribe";

/**
 * The subscription name for the machine's settings file: the file, then each written change. Main
 * opens it on its own channel and relays it to each window under the same name.
 */
export const MACHINE_SETTINGS_STREAM: Extract<
  keyof MachineSettingsMethodDescriptors,
  "machine.settings.subscribe"
> = "machine.settings.subscribe";

/** One daemon subscription the app opens, each a subscription of the generated method tables. */
export type DaemonStream =
  | typeof ACCOUNT_SIGN_IN_STREAM
  | typeof CONTROL_PLANE_STREAM
  | typeof PORT_SHARE_STREAM
  | typeof RETENTION_STREAM
  | typeof DATA_EXPORT_STREAM
  | typeof PREVIEW_PAGE_STREAM
  | typeof PREVIEW_SCREENCAST_STREAM
  | typeof PREVIEW_SERVER_STREAM
  | typeof SESSION_EVENT_STREAM
  | typeof RUN_STATE_EVENT_STREAM
  | typeof RUN_QUEUE_EVENT_STREAM
  | typeof PRESENCE_EVENT_STREAM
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
  | typeof RELATED_SESSION_STREAM
  | typeof WORKING_FOLDER_STREAM
  | typeof GIT_ACTION_STREAM
  | typeof CHANGE_REQUEST_STREAM
  | typeof DIFF_STREAM
  | typeof REVIEW_NOTE_STREAM
  | typeof WORKTREE_SETUP_STREAM
  | typeof WORKTREE_COPY_STREAM
  | typeof PROJECT_CLONE_STREAM
  | typeof TERMINAL_LIST_STREAM
  | typeof TERMINAL_OUTPUT_STREAM
  | typeof AGENT_DEFINITION_STREAM
  | typeof AGENT_LIST_STREAM
  | typeof SESSION_DRAFT_STREAM
  | typeof SESSION_ATTACHMENT_PREVIEW_STREAM
  | typeof SESSION_PROVIDER_COMMAND_STREAM
  | typeof SESSION_MCP_SERVER_STREAM
  | typeof SESSION_CONTEXT_STREAM
  | typeof CLOUD_TASK_STREAM
  | typeof VOICE_STATE_STREAM
  | typeof VOICE_CALL_STREAM
  | typeof VOICE_DICTATION_STREAM
  | typeof SKILL_LIST_STREAM
  | typeof TURN_USAGE_STREAM
  | typeof TURN_TASK_STREAM
  | typeof RUNNING_COMMAND_STREAM
  | typeof TOOL_CALL_STATUS_STREAM
  | typeof MACHINE_SETTINGS_STREAM;
