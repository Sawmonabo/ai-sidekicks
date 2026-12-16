import { useEffect, useMemo, useState } from "react";
import type { CommandId } from "@ai-sidekicks/contracts/command";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { CommandTail, type LiveCommand } from "#renderer/lib/running-command.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { followRunningCommands } from "#renderer/services/daemon/running-commands.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { RunningCommandsContext, type ShowCommand } from "#renderer/store/session/commands.js";

/** One set for the session, shared by its transcript, working line and open children. */
export function RunningCommands(props: {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const { bridge, sessionId } = props;
  const [show] = useState(() => new Emitter<ShowCommand>("show running command"));
  const [rows, setRows] = useState<readonly LiveCommand[]>([]);
  useEffect(() => {
    const tails = new Map<CommandId, CommandTail>();
    const attempts = new Map<CommandTail, Promise<DaemonReply<unknown>>>();
    return followRunningCommands(bridge, sessionId, (frame) => {
      if (frame.kind === "output") {
        tails.get(frame.commandId)?.append(frame.data);
        return;
      }
      const commands = frame.kind === "commands" ? frame.commands : [];
      const live = new Set(commands.map((command) => command.commandId));
      for (const [id, tail] of tails) {
        if (!live.has(id)) {
          tails.delete(id);
          attempts.delete(tail);
        }
      }
      const next = commands.map((command): LiveCommand => {
        const { commandId } = command;
        const tail = tails.get(commandId) ?? new CommandTail();
        tails.set(commandId, tail);
        const target = { sessionId, commandId };
        const perform = (action: string, request: Promise<DaemonReply<unknown>>): void => {
          attempts.set(tail, request);
          setRows((current) =>
            current.map((row) =>
              row.tail === tail && row.failure !== undefined ? { ...row, failure: undefined } : row,
            ),
          );
          void request.then((reply) => {
            if (attempts.get(tail) !== request) return;
            attempts.delete(tail);
            if (reply.status === "served" || reply.refusal.code === "agent.command.notInForeground")
              return;
            const failure = refusedActWords(action, reply.refusal);
            setRows((current) =>
              current.map((row) => (row.tail === tail ? { ...row, failure } : row)),
            );
          });
        };
        return {
          command,
          tail,
          stop: () => perform("stop", callDaemon(bridge, "agent.command.stop", target)),
          move: () =>
            perform(
              "move to background",
              callDaemon(bridge, "agent.command.background", {
                sessionId,
                target: { kind: "command", commandId },
              }),
            ),
          write: (input) =>
            perform(
              "send input",
              callDaemon(bridge, "agent.command.write", { ...target, ...input }),
            ),
        };
      });
      setRows((current) => {
        const failures = new Map(current.map((held) => [held.tail, held.failure]));
        return next.map((row) => ({ ...row, failure: failures.get(row.tail) }));
      });
    });
  }, [bridge, sessionId]);
  const reading = useMemo(() => ({ rows, show }), [rows, show]);
  return <RunningCommandsContext value={reading}>{props.children}</RunningCommandsContext>;
}
