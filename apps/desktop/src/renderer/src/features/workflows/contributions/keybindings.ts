import { EDITOR_ACTS } from "./editor.js";
// The chords the workflows screen claims in the keybinding table.

import { type Keybinding } from "#renderer/registries/commands/keybinding.js";
import { type WhenClauseKey } from "#renderer/registries/commands/when-clause/vocabulary.js";

/** The clause the workflows screen's commands and chords are live under. */
export const WHEN_ON_WORKFLOWS: WhenClauseKey = "onWorkflows";

/** Save can be invoked inside a text field. Editing keys there remain the field's. */
export const WORKFLOW_KEY_BINDINGS: readonly Keybinding[] = [
  ...EDITOR_ACTS.map((act) => ({
    commandId: `workflows.${act.id}`,
    chord: act.chord,
    when: WHEN_ON_WORKFLOWS,
    allowInTextInput: act.id === "save",
  })),
  { chord: "$mod+Alt+KeyN", commandId: "workflows.nextWaiting", when: WHEN_ON_WORKFLOWS },
  { chord: "$mod+Alt+Enter", commandId: "workflows.answerThisRun", when: WHEN_ON_WORKFLOWS },
];
