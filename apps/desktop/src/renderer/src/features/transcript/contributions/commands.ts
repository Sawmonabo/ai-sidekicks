// The transcript's commands for the command registry, built from the acts of whichever
// transcript is mounted when one is pressed. They are contributed at composition so they and
// their chords exist from the first frame. A closed transcript takes no press.

import { terminalTargets } from "#renderer/registries/commands/terminal.js";
import { readCommandWindow } from "#renderer/registries/commands/command-window.js";
import { type CommandDefinition } from "#renderer/registries/commands/definition.js";
import { type CommandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import {
  forwardActs,
  mountedTranscript,
  type TranscriptActs,
  type MountedTranscript,
} from "#renderer/registries/transcript/registry.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import { TRANSCRIPT_KEY_BINDINGS } from "./keybindings.js";
import { TRANSCRIPT_OWNER } from "./screens.js";

/**
 * The palette group every transcript command sits under. One binding because the group is also
 * a match field, and two spellings would split the palette's category list.
 */
export const TRANSCRIPT_COMMAND_GROUP = "Transcript";

/**
 * The clause the fold rows are offered under: a session is open and its transcript holds a run
 * group, so a person is never offered a fold with nothing to fold.
 */
const WHEN_TRANSCRIPT_HOLDS_RUN_GROUP = "sessionActive && transcriptHoldsRunGroup";

/**
 * Build this window's transcript commands. A function of the acts, not a constant, because
 * every `run` closes over one window's transcript.
 */
export function createTranscriptCommands(acts: TranscriptActs): readonly CommandDefinition[] {
  return [
    {
      id: "transcript.find",
      title: "Find in this session",
      description: "Opens or refocuses Find in the conversation or the focused terminal.",
      group: TRANSCRIPT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      keywords: ["search", "grep"],
      run: acts.openFind,
    },
    {
      id: "transcript.findNext",
      title: "Next match",
      description: "Moves to the next match while the find box is open.",
      name: "Find next match",
      group: TRANSCRIPT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      run: acts.stepFindNext,
    },
    {
      id: "transcript.findPrevious",
      title: "Previous match",
      description: "Moves to the previous match while the find box is open.",
      name: "Find previous match",
      group: TRANSCRIPT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      run: acts.stepFindPrevious,
    },
    {
      id: "transcript.closeFind",
      title: "Close find",
      description: "Closes the find box and clears the highlights, while it is open.",
      group: TRANSCRIPT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      run: acts.closeFind,
    },
    {
      id: "transcript.previousAsk",
      title: "Previous ask",
      description: "Moves to the previous message you sent.",
      group: TRANSCRIPT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      run: acts.previousAsk,
    },
    {
      id: "transcript.nextAsk",
      title: "Next ask",
      description: "Moves to the next message you sent.",
      group: TRANSCRIPT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      run: acts.nextAsk,
    },
    {
      id: "transcript.scrollToTail",
      title: "Jump to latest",
      group: TRANSCRIPT_COMMAND_GROUP,
      when: WHEN_SESSION_ACTIVE,
      keywords: ["follow", "bottom", "live"],
      run: acts.jumpToLatest,
    },
    {
      id: "transcript.foldEveryRun",
      title: "Fold every run",
      group: TRANSCRIPT_COMMAND_GROUP,
      when: WHEN_TRANSCRIPT_HOLDS_RUN_GROUP,
      keywords: ["fold", "collapse", "runs"],
      run: acts.foldEveryRun,
      takesChord: false,
    },
    {
      id: "transcript.unfoldEveryRun",
      title: "Unfold every run",
      group: TRANSCRIPT_COMMAND_GROUP,
      when: WHEN_TRANSCRIPT_HOLDS_RUN_GROUP,
      keywords: ["unfold", "expand", "open", "runs"],
      run: acts.unfoldEveryRun,
      takesChord: false,
    },
  ];
}

/**
 * Contribute the transcript's commands and chords to a window, under the owner its screen and
 * pane claims carry. The registry is owner-scoped, so composing twice replaces the rows instead
 * of raising on their ids. Takes the registry so a test contributes into one it owns.
 */
export function registerTranscriptCommands(
  registry: CommandContributionRegistry,
  transcript: MountedTranscript = mountedTranscript,
): void {
  registry.contribute({
    owner: TRANSCRIPT_OWNER,
    commands: createTranscriptCommands(
      forwardActs((act) => {
        if (
          (act === "openFind" ||
            act === "closeFind" ||
            act === "stepFindNext" ||
            act === "stepFindPrevious") &&
          terminalTargets.performFind(act)
        )
          return;
        transcript.perform(act, readCommandWindow());
      }),
    ),
    keyBindings: TRANSCRIPT_KEY_BINDINGS,
  });
}
