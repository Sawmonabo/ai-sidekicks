import type { ComposerControls, ControlChoice } from "#renderer/hooks/useComposerControls.js";
import { commandFailedRefusal } from "#renderer/registries/commands/refusal.js";
import type { CommandOutcome } from "../../types.js";
import { commandUnavailable, CONSOLE_COMMAND_REFUSAL_ORIGIN } from "./recognizer.js";
import { CONSOLE_WORDS } from "./words.js";

/** A named tier toggles only itself and never accepts extra text. */
export async function applySpeedCommand(
  choice: ControlChoice,
  argument: string,
): Promise<CommandOutcome> {
  if (argument !== "") return commandUnavailable(choice.name, "Use this speed without arguments");
  return (await choice.choose()) === false ? { status: "not-run" } : { status: "applied" };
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
  if (name === "voice" && argument.toLowerCase() === "settings")
    return Promise.resolve(commandUnavailable(name, "Voice settings aren’t available here"));
  if (name === "account" || name === "fast" || name === "level" || name === "plan")
    return Promise.resolve(commandUnavailable(name));
  if (name !== "model" && name !== "effort" && name !== "persistent") return undefined;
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
