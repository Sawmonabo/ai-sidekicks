// The composer feature's public entry: the registrations `app/` calls.

export { registerComposerCommands } from "./contributions/commands.js";
export { registerComposerView } from "./contributions/view.js";
export { registerComposerInlineCards } from "./contributions/inline-cards.js";
export { registerComposerKeybindings } from "./contributions/keybindings.js";
export { useCanMoveToBackground } from "./hooks/useCanMoveToBackground.js";
export { useSidekicksBadgeVisible } from "./strip/hooks/useSidekicksBadgeVisible.js";
