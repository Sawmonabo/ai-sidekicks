import type { ComposerControls } from "#renderer/hooks/useComposerControls.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { commandFailedRefusal } from "#renderer/registries/commands/refusal.js";
import { readSlashCommandName } from "../../slash-command-syntax.js";
import type { CommandOutcome } from "../../types.js";
import { CONSOLE_COMMAND_REFUSAL_ORIGIN } from "./recognizer.js";
import { CONSOLE_WORDS } from "./words.js";

/** These controls never become a provider message when a selection cannot be applied. */
export function selectsLead(name: string): boolean {
  return name === "model" || name === "effort" || name === "persistent";
}

/** Editing a message or steering another conversation cannot change the lead’s controls. */
export function blockedLeadControl(
  line: string,
  editing: boolean,
  recognized?: (word: string) => boolean,
): Refusal | undefined {
  const word = readSlashCommandName(line);
  if (word === undefined || !selectsLead(word) || recognized?.(word) === false) return undefined;
  return commandFailedRefusal(
    CONSOLE_COMMAND_REFUSAL_ORIGIN,
    { title: "run /" + word },
    editing
      ? "Finish editing the message first"
      : "Model and effort controls aren’t available in this box",
  );
}

/** Drafts and live sessions keep refused controls on the line. A cancelled menu or a failed
 * write has its own presentation. Only an accepted action clears the command. */
export function applyComposerControl(
  controls: ComposerControls,
  name: string,
  argument: string,
): Promise<CommandOutcome> | undefined {
  const applied = controls.apply(name, argument);
  if (applied !== false) {
    return Promise.resolve(applied).then((accepted) =>
      accepted ? { status: "applied" } : { status: "not-run" },
    );
  }
  if (!selectsLead(name)) return undefined;
  const cause =
    name === "persistent" && argument !== ""
      ? "Use /persistent without arguments"
      : (controls.read(name)?.unavailable ??
        (name === "persistent" ? controls.read(name)?.empty : undefined) ??
        (name === "model"
          ? "Choose an available model"
          : name === "effort"
            ? "Enter an effort level"
            : "Persistent effort isn’t available here"));
  return Promise.resolve({
    status: "refused",
    refusal: commandFailedRefusal(
      CONSOLE_COMMAND_REFUSAL_ORIGIN,
      { title: CONSOLE_WORDS.find(([word]) => word === name)?.[1] ?? name },
      cause,
    ),
  });
}
