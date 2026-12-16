// The repos feature's public entry: the registrations `app/` calls, and the provider of the
// alignment worker each window holds for the diffs it draws.

export { AlignmentWorkerProvider } from "./diff/components/AlignmentWorkerProvider.js";

export { plainSessionFolder, registerReposCommands } from "./contributions/commands.js";
export { registerReposInlineCards } from "./contributions/inline-cards.js";
export { registerReposPanes } from "./contributions/panes.js";
