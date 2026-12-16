// Capture the dispatching window before waiting for a command. Another window gaining focus
// must not inherit a delayed refusal. Unknown failures go to the diagnostic capture.

import type { Unsubscribe } from "#shared/preload-api.js";
import { RealClock } from "#renderer/lib/clock.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import { PublishedValue } from "#renderer/lib/published-value.js";
import { RefusalError, isRefusal, refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { isErrorInstance, lossyStringify, readGuardedProperty } from "#renderer/lib/wire/errors.js";
import type { CommandDefinition } from "./definition.js";

/** Publish how to capture the window taking a press. Only the app publishes it. */
export function publishCommandRefusalSink(read: () => CommandRefusalSink | undefined): Unsubscribe {
  return commandRefusals.publish(read);
}

/** Name the action without its subject or any internal id. */
export function commandFailedLine(
  command: Pick<CommandDefinition, "title" | "name">,
  cause: string | undefined,
): string {
  const name = command.name ?? command.title;
  const head = `Couldn't ${name.charAt(0).toLowerCase()}${name.slice(1)}`;
  return cause === undefined ? head : `${head} · ${cause}`;
}

/** A single command failure line, ready to draw as written. */
export function commandFailedRefusal(
  origin: string,
  command: Pick<CommandDefinition, "title" | "name">,
  cause: string | undefined,
): Refusal {
  return refuse(origin, COMMAND_FAILED, commandFailedLine(command, cause));
}

/** Capture the failure handler for this press before the command starts waiting on a reply. */
export function stateCommandFailure(
  origin: string,
  command: Pick<CommandDefinition, "id" | "title" | "name">,
): (failure: unknown) => void {
  const sink = commandRefusals.current?.();
  return (failure) => {
    const thrownRefusal: ExtendedRefusal | undefined =
      failure instanceof RefusalError ? failure.refusal : isRefusal(failure) ? failure : undefined;
    if (thrownRefusal === undefined || sink === undefined) {
      recordCommandFailure(origin, command.id, failure);
    }
    if (thrownRefusal?.code === COMMAND_FAILED) {
      sink?.(thrownRefusal);
      return;
    }
    const cause =
      thrownRefusal === undefined
        ? undefined
        : refusalCause(
            thrownRefusal.code,
            thrownRefusal.reason,
            thrownRefusal.detail,
            thrownRefusal.cause,
          );
    sink?.(commandFailedRefusal(origin, command, cause));
  };
}

/** Report a palette or chord command's failure in the window that ran it. */
export function reportCommandFailure(
  command: Pick<CommandDefinition, "id" | "title" | "name">,
  completion: Promise<void>,
): void {
  completion.catch(stateCommandFailure("commands", command));
}

type CommandRefusalSink = (refusal: Refusal) => void;

/** A command that has already named its act needs no second prefix. */
const COMMAND_FAILED = "command-failed";
const commandRefusals = new PublishedValue<() => CommandRefusalSink | undefined>();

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
