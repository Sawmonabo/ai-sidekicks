// Capture the dispatching window before waiting for a command. Another window gaining focus
// must not inherit a delayed refusal. Unknown failures go to the diagnostic capture.

import type { Unsubscribe } from "#shared/preload-api.js";
import { RealClock } from "#renderer/lib/clock.js";
import { failedActWords, refusedActWords } from "#renderer/lib/code-words.js";
import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import { PublishedValue } from "#renderer/lib/published-value.js";
import { RefusalError, isRefusal, refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { isErrorInstance, lossyStringify, readGuardedProperty } from "#renderer/lib/wire/errors.js";
import type { CommandDefinition, CommandFolder } from "./definition.js";

/** Publish how to capture the window taking a press. Only the app publishes it. */
export function publishCommandRefusalSink(read: CaptureCommandSink): Unsubscribe {
  return commandRefusals.publish(read);
}

/** Name the action without its subject or any internal id. */
export function commandFailedLine(
  command: Pick<CommandDefinition, "title" | "name">,
  cause: string | undefined,
): string {
  return failedActWords(commandAct(command), cause);
}

/** A single command failure line, ready to draw as written. */
export function commandFailedRefusal(
  origin: string,
  command: Pick<CommandDefinition, "title" | "name">,
  cause: string | undefined,
): Refusal {
  return refuse(origin, COMMAND_FAILED, commandFailedLine(command, cause));
}

/** Name a refused command once, wherever its caller draws the line. */
export function commandFailure(
  origin: string,
  command: Pick<CommandDefinition, "id" | "title" | "name">,
  failure: unknown,
): Refusal {
  const refusal: ExtendedRefusal | undefined =
    failure instanceof RefusalError ? failure.refusal : isRefusal(failure) ? failure : undefined;
  if (refusal === undefined) {
    recordCommandFailure(origin, command.id, failure);
    return commandFailedRefusal(origin, command, undefined);
  }
  if (refusal.code === COMMAND_FAILED && refusal.origin === origin) return refusal;
  return refuse(origin, COMMAND_FAILED, refusedActWords(commandAct(command), refusal));
}

/** Capture before invoking, since even a synchronous command can switch windows or sessions. */
export function captureCommandResult(): (
  command: CommandDefinition,
  completion: Promise<void>,
  folder?: CommandFolder,
) => void {
  const windowSink = commandRefusals.current?.();
  return (command, completion, folder) => {
    // Only a command that actually ran can supersede an earlier result.
    const settle = windowSink?.(command, folder);
    void completion.then(
      () => settle?.(undefined),
      (failure: unknown) => {
        if (settle === undefined) recordCommandFailure("commands", command.id, failure);
        else settle(commandFailure("commands", command, failure));
      },
    );
  };
}

function commandAct(command: Pick<CommandDefinition, "title" | "name">): string {
  const name = command.name ?? command.title;
  return name.charAt(0).toLowerCase() + name.slice(1);
}

type CommandSink = (
  command: Pick<CommandDefinition, "id" | "when" | "feedback">,
  folder?: CommandFolder,
) => (refusal: Refusal | undefined) => void;
type CaptureCommandSink = () => CommandSink | undefined;

/** A command that has already named its act needs no second prefix. */
const COMMAND_FAILED = "command-failed";
const commandRefusals = new PublishedValue<CaptureCommandSink>();

/** Records a command's own failure in the window's diagnostic capture, under its origin and id. */
function recordCommandFailure(origin: string, commandId: string, failure: unknown): void {
  const thrownMessage = readGuardedProperty(failure, "message");
  windowDiagnosticCapture.record({
    at: diagnosticStampAt(new RealClock()),
    severity: "error",
    source: origin,
    kind: "command-failed",
    detail: `${commandId}: ${
      isErrorInstance(failure) && typeof thrownMessage === "string"
        ? thrownMessage
        : lossyStringify(failure)
    }`,
  });
}
