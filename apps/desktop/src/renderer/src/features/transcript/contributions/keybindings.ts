import type { Keybinding } from "#renderer/registries/commands/keybinding.js";
import {
  WHEN_FIND_FOCUSED,
  WHEN_SESSION_ACTIVE,
} from "#renderer/registries/commands/when-clause/vocabulary.js";

/** The window handles modified keys. The find input handles its own keys through its bindings. */
export const TRANSCRIPT_KEY_BINDINGS: readonly Keybinding[] = [
  {
    chord: "$mod+f",
    commandId: "transcript.find",
    when: WHEN_SESSION_ACTIVE,
    allowInTextInput: true,
  },
  {
    chord: "$mod+Alt+BracketLeft",
    commandId: "transcript.previousAsk",
    when: WHEN_SESSION_ACTIVE,
    allowInTextInput: true,
  },
  {
    chord: "$mod+Alt+BracketRight",
    commandId: "transcript.nextAsk",
    when: WHEN_SESSION_ACTIVE,
    allowInTextInput: true,
  },
  { chord: "Enter", commandId: "transcript.findNext", when: WHEN_FIND_FOCUSED },
  {
    chord: "$mod+g",
    commandId: "transcript.findNext",
    when: WHEN_SESSION_ACTIVE,
    allowInTextInput: true,
  },
  { chord: "Shift+Enter", commandId: "transcript.findPrevious", when: WHEN_FIND_FOCUSED },
  { chord: "Escape", commandId: "transcript.closeFind", when: WHEN_FIND_FOCUSED },
];
