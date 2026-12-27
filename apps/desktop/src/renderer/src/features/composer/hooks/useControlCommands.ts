import { useMemo } from "react";
import { LEAD_CONTROL_NAMES, type ComposerControls } from "#renderer/hooks/useComposerControls.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { useRegisterCommands } from "#renderer/registries/commands/hooks/useRegisterCommands.js";
import { COMPOSE_COMMAND_GROUP } from "../contributions/commands.js";

/** Keep the palette on the draft it opened over. A disappeared chip retires its row. */
export function useControlCommands(controls: ComposerControls, draft: string): void {
  const commands = useMemo(
    () =>
      Object.entries(LEAD_CONTROL_NAMES).map(
        ([word, title]): CommandDefinition => ({
          id: "composer." + word,
          title,
          group: COMPOSE_COMMAND_GROUP,
          takesChord: false,
          get isUnavailable() {
            return controls.read(word)?.open === undefined;
          },
          target: {
            get id() {
              return controls.read(word)?.open === undefined ? undefined : draft;
            },
            subscribe: controls.subscribe,
          },
          run: () => controls.read(word)?.open?.(),
        }),
      ),
    [controls, draft],
  );
  useRegisterCommands("composer-controls", commands);
}
