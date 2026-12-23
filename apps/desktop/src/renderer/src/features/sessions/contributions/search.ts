import { SESSION_NAVIGATION_COMMANDS } from "./navigation.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { readCommandWindow } from "#renderer/registries/commands/command-window.js";
import type { CommandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { SESSIONS_COMMAND_GROUP } from "#renderer/registries/commands/groups.js";

/** The window whose session search the shortcut or palette asked to open. */
export const sessionSearchRequests: Emitter<Document> = new Emitter<Document>(
  "open session search",
);

/** Offer full-text search even before a window has opened its first session. */
export function registerSessionSearch(registry: CommandContributionRegistry): void {
  registry.contribute(SESSION_NAVIGATION_COMMANDS);
  const id = "session.search";
  registry.contribute({
    owner: id,
    commands: [
      {
        id,
        group: SESSIONS_COMMAND_GROUP,
        title: "Search all sessions",
        description: "Searches titles and message text across every session.",
        keywords: ["find", "messages", "tags", "archived"],
        run: () => {
          const target = readCommandWindow();
          if (target !== undefined) sessionSearchRequests.emit(target);
        },
      },
    ],
    keyBindings: [{ commandId: id, chord: "$mod+Shift+f", allowInTextInput: true }],
  });
}
