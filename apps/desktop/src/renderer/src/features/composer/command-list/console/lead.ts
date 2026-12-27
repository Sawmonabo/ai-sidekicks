import type { ComposerControls } from "#renderer/hooks/useComposerControls.js";
import { commandFailedRefusal } from "#renderer/registries/commands/refusal.js";
import type { CommandOutcome } from "../../types.js";
import { CONSOLE_COMMAND_REFUSAL_ORIGIN } from "./recognizer.js";
import { CONSOLE_WORDS } from "./words.js";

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
