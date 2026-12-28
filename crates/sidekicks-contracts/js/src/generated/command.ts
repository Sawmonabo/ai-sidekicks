// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The shell commands an agent started: one live list, and the acts stop, background, write and end input.

import type { ChildHandle } from "./agent/tree.js";
import type { ContentEncoding } from "./event/declared-variants.js";
import type { SourceEpoch, SourcePosition } from "./event/envelope.js";
import type { WireInstant } from "./internal/wire-scalars.js";
import type { SubscribeAcknowledgmentResponse } from "./jsonrpc/streaming.js";
import type { NullPayload } from "./method-descriptor.js";
import type { ToolCallId } from "./provider/tool-call.js";
import type { RunId } from "./run/id.js";
import type { EventCursor, SessionId } from "./session/id.js";

/** Backgrounding reached a command that no longer holds the foreground. */
export const AGENT_COMMAND_NOT_IN_FOREGROUND_CODE = "agent.command.notInForeground" as const;

/** The longest command id the daemon accepts. */
export const COMMAND_ID_MAX_LEN = 256 as const;

/** The most bytes a command's live tail keeps. The whole output lands as the tool result. */
export const COMMAND_OUTPUT_TAIL_BYTES = 65536 as const;

/**
 * The daemon's id for one running command, opaque to every client.
 */
export type CommandId = string & { readonly __brand: "CommandId" };
/**
 * One admission of a command wrapper or askpass on its original channel.
 */
export type CommandPartyId = string & { readonly __brand: "CommandPartyId" };
/**
 * One command's live output, even if the provider reuses its command id.
 */
export type CommandOutputId = string & { readonly __brand: "CommandOutputId" };
/**
 * One blocking call, independent of any provider's tool call id.
 */
export type BridgeWaitId = string & { readonly __brand: "BridgeWaitId" };
/**
 * One frame of the running-commands subscription: the whole set in start order (an empty set
 * takes the list away), or a piece of one command's output as it printed.
 */
export type AgentCommandSubscribeFrame =
  | {
      kind: "commands";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The commands, in start order.
       */
      commands: RunningCommand[];
      /**
       * Active bridge calls that the person can release independently.
       */
      bridgeWaits: BridgeWait[];
      /**
       * Live delegated runs the person released until the next wait.
       */
      backgroundChildren: RunId[];
    }
  | {
      kind: "output";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The command.
       */
      commandId: CommandId;
      /**
       * The occurrence that printed this piece.
       */
      outputId: CommandOutputId;
      /**
       * The exclusive byte offset reached by this piece. A slow reader may miss a prefix.
       */
      endOffset: number;
      /**
       * The live body reader still holds everything printed through this end.
       */
      fullOutputAvailable: boolean;
      /**
       * The output as it printed.
       */
      data: string;
    };
/**
 * The exact command, provider helper or bridge wait holding the foreground.
 */
export type AgentCommandBackgroundTarget =
  | {
      kind: "command";
      /**
       * The command.
       */
      commandId: CommandId;
      /**
       * The occurrence the person selected.
       */
      outputId: CommandOutputId;
    }
  | {
      kind: "helper";
      /**
       * The run it runs in.
       */
      runId: RunId;
      /**
       * Its handle.
       */
      childHandle: ChildHandle;
    }
  | {
      kind: "bridge";
      /**
       * The occurrence offered on the session's live subscription.
       */
      wait: BridgeWait;
    };
/**
 * How a command ended: it finished, it failed or the provider stopped it, or the person stopped
 * it.
 */
export type CommandEnding = "finished" | "failed" | "endedByPerson";

/**
 * The run waiting on a particular delegated run, even on a later turn of the caller.
 */
export interface BridgeWait {
  /**
   * This occurrence only.
   */
  waitId: BridgeWaitId;
  /**
   * The run that invoked the wait.
   */
  callerRunId: RunId;
  /**
   * The run selected by the caller's handle.
   */
  childRunId: RunId;
}
/**
 * The terminal's latest confirmed echo of a line an agent wrote. Only existing output
 * bytes are marked. The input itself never travels on the command feed.
 */
export interface CommandInputEcho {
  /**
   * The first UTF-8 byte of echoed text.
   */
  startOffset: number;
  /**
   * The exclusive UTF-8 byte end, before the line ending.
   */
  endOffset: number;
}
/**
 * A git or ssh prompt open on a command, in the prompt's own words.
 */
export interface CommandPrompt {
  /**
   * The admitted askpass instance waiting for this reply.
   */
  promptId: CommandPartyId;
  /**
   * The prompt's words.
   */
  text: string;
}
/**
 * One running command in a session, as every device draws its row.
 */
export interface RunningCommand {
  /**
   * The command.
   */
  commandId: CommandId;
  /**
   * The live output occurrence, valid until the command leaves the set.
   */
  outputId: CommandOutputId;
  /**
   * The committed invocation in this session, when the command has been paired.
   */
  openingSequence?: number;
  /**
   * Where the agent's last confirmed input appears in this output.
   */
  inputEcho?: CommandInputEcho;
  /**
   * The run that started it.
   */
  runId: RunId;
  /**
   * The tool call that started the command, when the provider reports the association.
   */
  toolCallId?: ToolCallId;
  /**
   * The command as the agent ran it.
   */
  name: string;
  /**
   * When it started.
   */
  startedAt: WireInstant;
  /**
   * True only while the provider holds the agent's turn on this command.
   */
  waitingInForeground: boolean;
  /**
   * Whether the person can release the agent's wait on this command.
   */
  canMoveToBackground: boolean;
  /**
   * Whether the provider holds this command's output until it ends or moves to the background.
   */
  outputHeld: boolean;
  /**
   * True when the command can take typed input for its whole run, so its row has an input line.
   */
  acceptsInput: boolean;
  /**
   * True while the daemon reads from the system that the command is blocked reading its input.
   */
  waitingForInput: boolean;
  /**
   * True while the command's terminal has echo off, as at a password prompt, so the input line
   * masks what is typed; read from the terminal's settings, a Windows console's input mode, or
   * an open prompt's kind, whether or not the command is waiting.
   */
  echoOff: boolean;
  /**
   * A git or ssh prompt open on the command; absent otherwise.
   */
  prompt?: CommandPrompt;
}
/**
 * `agent.command.subscribe`: the session whose running commands the subscription follows.
 */
export interface AgentCommandSubscribeRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
}
/**
 * The running command to locate in the transcript or to stop.
 */
export interface AgentCommandRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The command.
   */
  commandId: CommandId;
  /**
   * The occurrence the person selected.
   */
  outputId: CommandOutputId;
}
/**
 * The opening of a command, for a session window or a child run's forward page.
 */
export interface AgentCommandLocation {
  /**
   * The row's own cursor, for a read around the row.
   */
  cursor: EventCursor;
  /**
   * The cursor directly before it, for a forward read that includes the row.
   */
  afterCursor: EventCursor;
}
/**
 * The provider acknowledged the stop or the selected command is already gone.
 */
export interface AgentCommandStopResponse {
  /**
   * The command.
   */
  commandId: CommandId;
  /**
   * True once the provider acknowledged the stop or the selected command is gone.
   */
  stopped: true;
}
/**
 * `agent.command.background`: moves a command or a helper the agent is waiting on to the
 * background, so the agent's turn continues; a command's output then streams into its row.
 * A bridge wait can be released even on a provider without native background controls.
 */
export interface AgentCommandBackgroundRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The command or the helper.
   */
  target: AgentCommandBackgroundTarget;
}
/**
 * The command or the helper no longer holds the agent's turn.
 */
export interface AgentCommandBackgroundResponse {
  /**
   * The command or the helper the request named.
   */
  target: AgentCommandBackgroundTarget;
  /**
   * Always false.
   */
  waitingInForeground: false;
}
/**
 * `agent.command.write`: typed input, `End input`, or both, for a command that takes input or has
 * a prompt open, whether or not it is waiting. `text` goes to the command or answers its prompt,
 * and `endOfInput` then ends its input as end of file does on a terminal, or answers an open
 * prompt with nothing. A write carries text, the end of input, or both.
 */
export interface AgentCommandWriteRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The command.
   */
  commandId: CommandId;
  /**
   * The occurrence the person selected.
   */
  outputId: CommandOutputId;
  /**
   * Required for the open askpass prompt. Omitted for ordinary command input.
   */
  promptId?: CommandPartyId;
  /**
   * The typed text.
   */
  text?: string;
  /**
   * Whether the input ends after the text.
   */
  endOfInput?: boolean;
}
/**
 * The `agent.command.ended` payload: one command's ending, which takes the epoch stamp. A
 * shared shell supplies the rendered output as the body. A provider may supply its own
 * summary when it stopped the command.
 */
export interface AgentCommandEndedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The run.
   */
  runId: RunId;
  /**
   * The command.
   */
  commandId: CommandId;
  /**
   * The ended occurrence. Its live output expires with the command.
   */
  outputId: CommandOutputId;
  /**
   * The tool call that started the command, where the provider named one: the command's
   * turn is the turn that call opened in.
   */
  toolCallId?: ToolCallId;
  /**
   * The committed invocation in this session, when the command has been paired.
   */
  openingSequence?: number;
  /**
   * How it ended.
   */
  ending: CommandEnding;
  /**
   * The process's exit code.
   */
  exitCode?: number;
  /**
   * How long it ran, in milliseconds.
   */
  durationMs: number;
  /**
   * The superseded execution epoch the row was delivered for; comes with `sourcePosition`.
   */
  sourceEpoch?: SourceEpoch;
  /**
   * The run position the row occupies within its epoch; comes with `sourceEpoch`.
   */
  sourcePosition?: SourcePosition;
  /**
   * The stored body's UTF-8 byte length.
   */
  contentLength?: number;
  /**
   * How the stored body is encoded, present only when it is compressed.
   */
  contentEncoding?: ContentEncoding;
}

export {
  validateAgentCommandEndedPayload,
  validateCommandEnding,
  validateCommandId,
  validateCommandOutputId,
  validateCommandPartyId,
} from "./checks/command.js";

/** The methods of {@link COMMAND_METHOD_DESCRIPTORS}, each with its kind. */
export interface CommandMethodDescriptors {
  readonly "agent.command.subscribe": {
    readonly method: "agent.command.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.command.locate": {
    readonly method: "agent.command.locate";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.command.stop": {
    readonly method: "agent.command.stop";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.command.background": {
    readonly method: "agent.command.background";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "agent.command.write": {
    readonly method: "agent.command.write";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link COMMAND_METHOD_DESCRIPTORS}. */
export interface CommandMethodTypes {
  readonly "agent.command.subscribe": {
    readonly params: AgentCommandSubscribeRequest;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: AgentCommandSubscribeFrame;
  };
  readonly "agent.command.locate": {
    readonly params: AgentCommandRequest;
    readonly result: AgentCommandLocation;
  };
  readonly "agent.command.stop": {
    readonly params: AgentCommandRequest;
    readonly result: AgentCommandStopResponse;
  };
  readonly "agent.command.background": {
    readonly params: AgentCommandBackgroundRequest;
    readonly result: AgentCommandBackgroundResponse;
  };
  readonly "agent.command.write": {
    readonly params: AgentCommandWriteRequest;
    readonly result: NullPayload;
  };
}
/** The `agent.command.*` methods. */
export const COMMAND_METHOD_DESCRIPTORS: CommandMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "agent.command.subscribe": /* @__PURE__ */ Object.freeze({
    method: "agent.command.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.command.locate": /* @__PURE__ */ Object.freeze({
    method: "agent.command.locate",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.command.stop": /* @__PURE__ */ Object.freeze({
    method: "agent.command.stop",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.command.background": /* @__PURE__ */ Object.freeze({
    method: "agent.command.background",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "agent.command.write": /* @__PURE__ */ Object.freeze({
    method: "agent.command.write",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
});
