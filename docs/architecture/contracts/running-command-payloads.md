# Running Command Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Running-Command Method Registry (Plan-003)

The console's window onto the shell commands an agent started. The provider decides how a command runs and the console never forces it — it sets no time limit of its own, never chooses foreground or background for a command, and never reports a command's processor or memory use. The console reads and controls that live set through the `agent.command.*` calls over the **daemon JSON-RPC transport only**. The running set is the daemon's own, folded from what each provider's driver reports — Claude Code's whole-set change notification (which a repeated handshake also returns after a reconnect), Codex's background-terminal listing — so a reconnect converges without a client reconciling two readings.

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `agent.command.subscribe` | `subscription` | `AgentCommandSubscribeRequest` | `SubscribeAcknowledgmentResponse`, then `AgentCommandSubscribeFrame` frames |
| `agent.command.locate` | `query` | `AgentCommandRequest` | `AgentCommandLocation` |
| `agent.command.stop` | `mutation` | `AgentCommandRequest` | `AgentCommandStopResponse` |
| `agent.command.background` | `mutation` | `AgentCommandBackgroundRequest` | `AgentCommandBackgroundResponse` |
| `agent.command.write` | `mutation` | `AgentCommandWriteRequest` | `NullPayload` |

Each command action and output frame names both `commandId` and `outputId`. The daemon assigns one output ID to each live command. Two runs may use the same command ID. The client keeps separate output and controls for each, and an action on an ended command cannot reach its replacement.

A press on a running command's name opens its tool call. The window matches `openingSequence` to the committed invocation in the same run with the same tool call ID. A command awaiting that pairing keeps its controls in the running list. If the opening has left the window, `agent.command.locate` looks it up in the session's readable log using the command in that session's live set. It returns `session.notFound` for a missing session or `transcript.row.notFound` when there is no matching opening.

**Bridge waits.** Each blocking `agent_wait` on a resolved child appears in `bridgeWaits` on the session's command subscription. A status check with no wait offers no control. The `bridge` target of `agent.command.background` returns that one call to its caller. The child keeps working. The daemon matches the session, caller run, child run and unique wait ID. A stale press returns `agent.command.notInForeground` and adds no line. The child's row reads `in background` once its last foreground wait is released. A new blocking wait or the end of that child run clears the mark. These controls require no provider capability and create no command row or user message.

**Provider controls.** `agent.command.background` also moves a command or a native helper. Its `command` target acts only on a row that carries `Move to background`, which the row's `canMoveToBackground` says the session's provider offers for that command: today Claude Code's driver offers it on a command its agent waits on in the foreground, and Codex's on none, because every Codex command already streams. Its `helper` target is Ctrl+B in a helper's transcript: it names a provider's own helper as the session's agent tree does, by the run it runs in and its handle, and moves it when a thread waits on it in the foreground: on Claude Code through its own background request on the call that started it; on Codex by steering one short note into the turn of the conversation whose open wait waits on it, saying the person moved the agents it waits on to the background, to carry on without waiting, and that they keep running. Codex's newer multi-agent wait waits on every live helper of its conversation and wakes on that steer, so once Codex takes the note each of them is recorded in the background; the note is the app's, never a message of the person's, so it reaches no queue, draft, search or undo point, and a later wait on that conversation waits on them again and ends their move. A handle the tree does not hold under that run is refused `agent.childRun.notFound`, a helper already in the background or finished `agent.command.notInForeground` (so is a helper a resumed Claude Code process carries on: the call that waited on it ended with the earlier process, and the resumed one runs it with no call waiting, which is Claude Code's resume and no fault of the move; so is a Codex helper whose conversation has no wait open, or whose open wait a move already steered), a Codex helper its older multi-agent tools spawned, whose wait wakes on no steer, `provider.capability.unsupported`, and Codex's own refusal of the steer comes back in Codex's words. Each driver declares whether it moves a command and whether it moves a helper (the capability flags `commandBackground` and `helperBackground`), and the daemon refuses either target `provider.capability.unsupported` from that declaration, before it looks for the command or the helper. The console offers only the native targets the provider supports. `agent.command.write` carries what the person typed on a command's input line, or `End input`. A command that can take input, a Codex command given a terminal or one an agent ran with `shell_run`, carries that line for its whole run, so a write is taken whether or not the command is waiting; the waiting signal only brings the line forward and marks the session waiting. `End input` ends the command's input as end of file does on a terminal. A git or ssh prompt that would open the terminal raises the same input line with the prompt's own words, on any command, and there `End input` answers the prompt with nothing, as closing the prompt would. Stop, background and write are each refused with `provider.unavailable` when the session's provider cannot take the act now and with `provider.timeout` when it gave no answer in time, as run control's acts are; a stop answers `stopped: true` once the provider has acknowledged it or the selected command is already gone.

```ts
// One running command, in the order the commands started. `name` is the command as the agent ran
// it, which is also what the transcript row shows; `startedAt` is what the live timer counts from,
// so the timer is a rendering of one fact rather than a second clock. `waitingInForeground` is true
// only where the provider is holding the agent's turn on this command, which is the one state the
// background act applies to; while it is false the row and its list entry read `in background ·`.
// Each driver sets it from its provider's own signal. Claude Code's sets it false for a command
// started with `run_in_background`, one a `task_updated` frame moves to the background and one
// its `background_tasks_changed` set lists, whether the person or Claude Code itself moved it,
// and true only for a foreground command its agent waits on. Codex's sets it true at
// the command item's start and false at the agent's first check of the command's output, the
// first `item/commandExecution/terminalInteraction` frame for that item (Codex's `write_stdin`,
// which hands the output back to the agent whether or not it also writes input; a later one
// changes nothing), or, for a command the agent never checked, at the end of the turn that
// started it, a service exit ending every turn.
interface RunningCommand {
  commandId: string;
  // UUID of this live output. A reused command id gets a fresh output id.
  outputId: string;
  // Latest confirmed agent input in this live output. UTF-8 byte range excludes the line ending.
  inputEcho?: { startOffset: number; endOffset: number };
  runId: RunId;
  // The call that started it, when the provider reports the association.
  toolCallId?: ToolCallId;
  // Session event sequence of the committed invocation, once paired.
  openingSequence?: number;
  name: string;
  startedAt: string;
  waitingInForeground: boolean;
  // True while the session's provider offers to move this waited-on command to the background, its
  // output held until the command ends; only then does the row carry `Move to background`.
  canMoveToBackground: boolean;
  // True for a command that can take typed input for its whole run, a Codex command given a
  // terminal or one an agent ran with `shell_run`, so its row carries the input line from start to
  // end; false for a Claude Code Bash command and a Codex command started without a terminal, whose
  // input the provider closed.
  acceptsInput: boolean;
  // True while the command is waiting on its own input, read from the system (the kernel's state,
  // or on macOS the innermost call `sample` shows) by the daemon, through its command wrapper for a
  // Codex command and through the shell table for a command in a session's shell. It brings the
  // input line forward and marks the session waiting, and the waiting mark is kept with the
  // session, so every device shows it.
  waitingForInput: boolean;
  // The command's terminal echo state while it takes input or has a prompt open, whether or not it
  // is waiting: true while echo is off, as at a password prompt, so the input line masks what is
  // typed. Read from the terminal's settings through its master side on macOS and Linux, from the
  // console's input mode on Windows, and from an open askpass prompt's kind for git and ssh.
  echoOff: boolean;
  // Set only while a git or ssh prompt is open on the command through the askpass variables: the
  // prompt's own words, which the line shows, since the prompt prints nothing to the command's
  // output.
  prompt?: { promptId: CommandPartyId; text: string };
}
interface BridgeWait {
  waitId: string;
  callerRunId: RunId;
  childRunId: RunId;
}
interface AgentCommandSubscribeRequest {
  sessionId: SessionId;
}
// One frame of the subscription: the WHOLE set, or a piece of one command's output as it printed.
// The set is whole on each `commands` frame, because the provider's own change notification carries
// the whole set and a subscriber composing deltas could hold a command the provider has already
// dropped. The set going empty is what takes the view away.
type AgentCommandSubscribeFrame =
  | {
      kind: "commands";
      sessionId: SessionId;
      commands: RunningCommand[];
      bridgeWaits: BridgeWait[];
      backgroundChildren: RunId[];
    }
  | {
      kind: "output";
      sessionId: SessionId;
      commandId: string;
      outputId: string;
      data: string;
      // Exclusive UTF-8 byte end of data since the command began, including skipped bytes.
      endOffset: number;
      // The session still has a complete prefix through this end.
      fullOutputAvailable: boolean;
    };

interface AgentCommandRequest {
  sessionId: SessionId;
  commandId: string;
  outputId: string;
}
interface AgentCommandLocation {
  // Read the session window around this cursor.
  cursor: EventCursor;
  // Read a child run forward from here to include the opening as its first row.
  afterCursor: EventCursor;
}

// Ending a command is never a bare failure to the agent: the row records that the person ended it,
// and the agent receives one short message naming the stopped command, so its next step reads an
// instruction rather than an unexplained error. Stopping every command in a session is this same
// verb once per running command — there is no sweep verb, and nothing here touches an agent.
interface AgentCommandStopResponse {
  commandId: string;
  // True once the provider acknowledged the stop or the selected command is gone.
  stopped: true;
}

// Moving a waited-on command or helper to the background continues the agent's turn; a command's
// output then streams into its own row. Native controls require provider support.
// The bridge releases only a current wait on this session's subscription.
type AgentCommandBackgroundTarget =
  | { kind: "command"; commandId: string; outputId: string }
  // A provider's own helper, named as the agent tree names it.
  | { kind: "helper"; runId: RunId; childHandle: string }
  | { kind: "bridge"; wait: BridgeWait };
interface AgentCommandBackgroundRequest {
  sessionId: SessionId;
  target: AgentCommandBackgroundTarget;
}
interface AgentCommandBackgroundResponse {
  target: AgentCommandBackgroundTarget;
  waitingInForeground: false;
}

// Typed input, or `End input`, for a command that takes input or has a prompt open, taken whether
// or not `waitingForInput` is true; a write to a command that does neither is refused. It goes one
// of three ways. A Codex command in a terminal takes `text` through Codex's `process/write`, which
// the daemon's command wrapper copies into the command's terminal; a command an agent ran with
// `shell_run` takes it written into that session's shell; either way `endOfInput` writes the
// terminal's end-of-file character. An open askpass prompt takes `text` as its answer, which the
// daemon seals to the askpass program's own key and leaves in the command channel for that program
// alone, and there `endOfInput` answers it with nothing, as closing the prompt would. A read waits
// for the person or `End input`, bounded only by the provider's and the runtime's own limits. The
// call answers `null`.
interface AgentCommandWriteRequest {
  sessionId: SessionId;
  commandId: string;
  outputId: string;
  // Supply the open prompt's id for its answer or cancellation. Omit it for ordinary input.
  // A new, closed or mismatched prompt makes the write fail with agent.command.takesNoInput.
  promptId?: CommandPartyId;
  text?: string;
  endOfInput?: boolean;
}
```

**Typed input.** Codex can report an agent write after the command has printed more. The row marks a single line only when the terminal was waiting with echo on and the exact input appeared at that point. Checks without input, masked prompts, a person's input and uncertain echoes get no mark. The feed carries only offsets into existing output. The mark adds nothing to the printed text or a copy.

**Opening a live output.** A slow subscriber receives at most the latest 64 KiB of a command. For a missing prefix, `Show full output` and `Copy output` use [transcript.body.read](./transcript-payloads.md) with the current command's `outputId` and the last frame's `endOffset`. The same source identifies every part. Beyond those tails the daemon keeps up to 16 MiB of earlier output per session. A command that exceeds the remaining space loses its prefix, reports `fullOutputAvailable: false` and keeps streaming its tail. The row explains when earlier output is unavailable. Only complete output can be copied. The live body expires when the command leaves the set.

**Two records the flow folds.** A command's output arrives as an `output` frame of `agent.command.subscribe` and streams into that command's own row as it prints; the row is the one home for the whole output, and the live view above it is a window onto the same rows rather than a second copy. A command settles as `agent.command.ended`, carrying its `outputId` so Undo can verify the exact command ended. The ending retains `openingSequence` when known, so an invocation that reuses the same tool call ID stays separate. It also records which of the three endings it was — it finished, it failed, or the person ended it — because a row that cannot say which of the three happened cannot be read. A command the provider stopped itself (Claude Code's time limit on a background command, the agent's own `TaskStop`, or a worker restart) ends `failed`, and the provider's summary of it is the event's body, kept in `content_payload` beside the payload as every provider prose body is, with the payload's `contentLength` (and `contentEncoding` on a compressed body) describing it. The row shows the summary as its ending. For a command run in a session's shell, the body holds the rendered terminal output for any ending. The taxonomy is [Spec-005](../../specs/005-session-event-taxonomy-and-audit-log.md)'s.

**The command list is `session.providerCommand.subscribe`.** The `/` list a session offers is its live provider process's, or while none runs the list the driver reads at rest. On every provider its Skills group is the skills the daemon lists (`skill.list`), a skill the session's provider cannot run left out, and the composer joins that list with the provider's half this subscription carries; `skill.list` is the one inventory, and the provider's own enumeration only shows what it loaded and is never a second registry. On Claude Code the process's first frame, replaced whole by each `commands_changed` push, supplies only its own words that are not skills, and a new process — a new session, a switch of provider or worktree at its boundary — brings a new frame and a new list; on Codex, whose wire parses no slash text, the words are the console's own. A provider's own skill enumeration (Codex's `skills/list`) is read only for what it loaded, so a skill the provider failed to load stays listed and grayed with its load error, which the daemon matches to its row and the composer draws as given. Each working tool server's prompts join it; Codex never asks a server for its prompts, so on a Codex session the daemon lists and reads them itself through its own MCP client, for every server it can reach. The subscription takes `SessionAddressedRequest` and emits `SessionProviderCommandList` (`{sessionId, commands, serverPrompts}`), the whole list on every emission (provider-driver-payloads.md §Plan-003), over the daemon JSON-RPC transport only.

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `session.providerCommand.subscribe` | `subscription` | `SessionAddressedRequest` | `SubscribeAcknowledgmentResponse`, then `SessionProviderCommandList` frames |
